use f1r3fly_models::casper::DeployDataProto;
use f1r3fly_models::rust::casper::protocol::casper_message::DeployData;
use f1r3fly_models::rust::deploy_request::DeployRequest;
use node_cli::f1r3fly_api::{DeployExecution, DeployExecutionReceipt};
use node_cli::{DeployOptions, Endpoint, NodeHttp, SignedDeploy, UnsignedDeploy};
use prost::Message;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[test]
fn public_node_vectors_verify_on_canary() {
    let vectors: Value =
        serde_json::from_str(include_str!("fixtures/canary-signing.json")).unwrap();
    for vector in vectors["vectors"].as_array().unwrap() {
        let request: DeployRequest = serde_json::from_value(vector["request"].clone()).unwrap();
        let signed = request.to_signed().unwrap();
        let bytes = hex::decode(vector["signed_proto_hex"].as_str().unwrap()).unwrap();
        let stored = SignedDeploy::from_bytes(&bytes).unwrap();
        assert_eq!(stored.to_bytes(), bytes);
        assert_eq!(stored.id(), vector["deploy_id"]);
        if !vector["wire_only"].as_bool().unwrap() {
            let options = DeployOptions {
                phlo_limit: signed.data.phlo_limit as u64,
                phlo_price: signed.data.phlo_price.to_string().parse().unwrap(),
                expiration: signed.data.expiration_timestamp,
                timestamp: Some(signed.data.time_stamp),
            };
            let unsigned = UnsignedDeploy::new(
                &signed.data.term,
                &options,
                signed.data.valid_after_block_number,
                &signed.data.shard_id,
            )
            .unwrap();
            let key = secp256k1::PublicKey::from_slice(&signed.pk.bytes).unwrap();
            assert_eq!(
                hex::encode(unsigned.digest(&key).unwrap()),
                vector["signing_hash_hex"]
            );
            assert_eq!(unsigned.with_signature(&key, &signed.sig).unwrap(), stored);
        }
        assert_eq!(hex::encode(&signed.sig), vector["deploy_id"]);
        assert_eq!(
            hex::encode(DeployData::to_proto_ref(&signed).encode_to_vec()),
            vector["signed_proto_hex"]
        );
        let bytes = hex::decode(vector["unsigned_proto_hex"].as_str().unwrap()).unwrap();
        let mut proto = DeployDataProto::decode(bytes.as_slice()).unwrap();
        proto.deployer = hex::decode(request.deployer).unwrap().into();
        proto.sig = signed.sig.clone();
        proto.sig_algorithm = "secp256k1".into();
        DeployData::from_proto(proto.clone()).unwrap();
        proto.term.push(' ');
        assert!(DeployData::from_proto(proto).is_err());
    }
}

async fn status_with_receipt(receipt: Value) -> Result<String, String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        for (path, body) in [
            (
                "/api/deploy-finalization-status/abcd",
                json!({"state":"Finalized","rejection_count":0,"latest_block_hash":"block"}),
            ),
            ("/api/deploy/offered/abcd/receipt", receipt),
        ] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                stream.read_exact(&mut byte).await.unwrap();
                request.push(byte[0]);
            }
            assert!(String::from_utf8(request)
                .unwrap()
                .starts_with(&format!("GET {path} HTTP/1.1\r\n")));
            let body = body.to_string();
            let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    let result = NodeHttp::new(Endpoint::parse(&format!("http://127.0.0.1:{port}")).unwrap())
        .unwrap()
        .deploy_finalization_status("abcd")
        .await
        .map(|status| status.unwrap().state)
        .map_err(|error| error.to_string());
    server.await.unwrap();
    result
}

#[tokio::test]
async fn inclusion_waits_for_execution_and_rejects_failed_or_unverifiable_outcomes() {
    for status in ["unknown", "pending", "ordered"] {
        assert_eq!(
            status_with_receipt(
                json!({"deployId":"abcd","status":status,"blockHash":"block","receipt":null})
            )
            .await
            .unwrap(),
            "Pending"
        );
    }
    for outcome in [
        "Completed",
        "NotRun",
        "UserFailure",
        "Exhausted",
        "Conflicted",
        "Overdrawn",
        "Voided",
    ] {
        let receipt = json!({"deployId":"abcd","status":"executed","blockHash":"block","receipt":{"outcome":outcome,"commPhlo":3,"computePhlo":17,"eventCount":1}});
        assert_eq!(
            status_with_receipt(receipt).await.unwrap(),
            if outcome == "Completed" {
                "Finalized"
            } else {
                "Failed"
            }
        );
    }
    for receipt in [
        json!({"deployId":"abcd","status":"notRetained","blockHash":"block","receipt":null}),
        json!({"deployId":"abcd","status":"executed","blockHash":"block","receipt":null}),
        json!({"deployId":"abcd","status":"executed","blockHash":"block","receipt":{"outcome":"future-value","commPhlo":0,"computePhlo":0,"eventCount":0}}),
        json!({"deployId":"other","status":"pending","receipt":null}),
    ] {
        assert!(status_with_receipt(receipt).await.is_err());
    }
    assert_eq!(status_with_receipt(json!({"deployId":"abcd","status":"executed","blockHash":"another-block","receipt":{"outcome":"Completed","commPhlo":1,"computePhlo":2,"eventCount":1}})).await.unwrap(), "Pending");
}

#[test]
fn execution_cost_is_exact_and_cannot_wrap() {
    let mut receipt = DeployExecutionReceipt {
        outcome: "Completed".into(),
        comm_phlo: 9_007_199_254_740_993,
        compute_phlo: 17,
        event_count: 0,
    };
    assert_eq!(receipt.cost().unwrap(), 9_007_199_254_741_010);
    receipt.comm_phlo = u64::MAX;
    assert!(receipt.cost().is_err());
    let execution: DeployExecution = serde_json::from_value(json!({"deployId":"abcd","status":"executed","receipt":{"outcome":"Completed","commPhlo":0,"computePhlo":0,"eventCount":0}})).unwrap();
    assert!(execution.for_block("block").is_err());
}

#[test]
fn native_transfer_rejects_unrepresentable_amounts_before_signing() {
    let key = secp256k1::SecretKey::new(&mut secp256k1::rand::rng());
    let public = hex::encode(
        key.public_key(&secp256k1::Secp256k1::new())
            .serialize_uncompressed(),
    );
    let address = node_cli::utils::CryptoUtils::generate_vault_address(&public).unwrap();
    assert!(node_cli::vault::build_transfer_rholang(&address, &address, &0u8.into()).is_err());
    assert!(node_cli::vault::build_transfer_rholang(
        &address,
        &address,
        &(i64::MAX as u64 + 1).into()
    )
    .is_err());
    assert!(
        node_cli::vault::build_transfer_rholang(&address, &address, &(i64::MAX as u64).into())
            .is_ok()
    );
}
