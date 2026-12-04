//! Client for a node's HTTP API.

use crate::deploy::SignedDeploy;
use f1r3fly_models::rust::casper::protocol::casper_message::DeployData;
use f1r3fly_models::rust::deploy_request::DeployRequest;
use serde::{Deserialize, Serialize};

use crate::endpoint::Endpoint;
use crate::error::{Error, Result};
use crate::f1r3fly_api::{
    Balance, BlockSummary, DeployDetail, DeployExecution, DeployFinalizationStatus,
    ExploratoryValues,
};
use crate::utils::http::{http_error, is_deploy_not_found, json, send, EXPLORATORY_RETRY_BACKOFF};

/// A node's HTTP API at one endpoint. Cloning shares the connection pool.
#[derive(Clone, Debug)]
pub struct NodeHttp {
    endpoint: Endpoint,
    client: reqwest::Client,
}

impl NodeHttp {
    pub fn new(endpoint: Endpoint) -> Result<Self> {
        let client = endpoint.http_client()?;
        Ok(NodeHttp { endpoint, client })
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub async fn submit(&self, deploy: &SignedDeploy) -> Result<String> {
        let id = deploy.id();
        let url = self.endpoint.join("/api/deploy");
        let signed = DeployData::from_proto(deploy.proto().clone())
            .map_err(|e| Error::invalid("signed deploy", e))?;
        let body = DeployRequest::from_signed(&signed);
        let response = send(self.client.post(&url).json(&body), &url).await?;
        if !response.status().is_success() {
            let error = http_error(response, &url).await;
            if let Error::Http { message, .. } = &error {
                if message.contains("Deploy already known") && message.contains(&id) {
                    return Ok(id);
                }
            }
            return Err(error);
        }
        let text = response
            .text()
            .await
            .map_err(|e| Error::transport(&url, e))?;
        let answered = serde_json::from_str::<String>(&text).unwrap_or(text);
        let answered = answered
            .rsplit_once("DeployId is:")
            .map_or(answered.as_str(), |(_, id)| id);
        if answered.trim() != id {
            return Err(Error::decode(
                "deploy response",
                "the node returned a different deploy ID",
            ));
        }
        Ok(id)
    }

    /// GET `path` as JSON.
    pub async fn get_json(&self, path: &str) -> Result<serde_json::Value> {
        let url = self.endpoint.join(path);
        let response = send(self.client.get(&url), &url).await?;
        if !response.status().is_success() {
            return Err(http_error(response, &url).await);
        }
        json(response, &url, "JSON response").await
    }

    /// GET `path` as text.
    pub async fn get_text(&self, path: &str) -> Result<String> {
        let url = self.endpoint.join(path);
        let response = send(self.client.get(&url), &url).await?;
        if !response.status().is_success() {
            return Err(http_error(response, &url).await);
        }
        response.text().await.map_err(|e| Error::transport(url, e))
    }

    /// GET `path`, answering `None` when the node has no such deploy.
    async fn get_deploy_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        what: &'static str,
    ) -> Result<Option<T>> {
        let url = self.endpoint.join(path);
        let response = send(self.client.get(&url), &url).await?;
        if !response.status().is_success() {
            let error = http_error(response, &url).await;
            return if is_deploy_not_found(&error) {
                Ok(None)
            } else {
                Err(error)
            };
        }
        json(response, &url, what).await.map(Some)
    }

    /// The deploy as `/api/deploy/{id}` describes it.
    pub async fn get_deploy(&self, deploy_id: &str) -> Result<Option<serde_json::Value>> {
        self.get_deploy_json(&format!("/api/deploy/{deploy_id}"), "deploy")
            .await
    }

    pub async fn get_deploy_detail(&self, deploy_id: &str) -> Result<Option<DeployDetail>> {
        let Some(mut detail): Option<DeployDetail> = self
            .get_deploy_json(&format!("/api/deploy/{deploy_id}"), "deploy detail")
            .await?
        else {
            return Ok(None);
        };
        let execution = self.execution_receipt(deploy_id).await?;
        let receipt = execution.for_block(&detail.block_hash)?.ok_or_else(|| {
            Error::decode("deploy detail", "execution is not available for this block")
        })?;
        detail.cost = receipt.cost()?;
        detail.errored = receipt.outcome != "Completed";
        detail.system_deploy_error = detail.errored.then(|| receipt.outcome.clone());
        Ok(Some(detail))
    }

    pub async fn execution_receipt(&self, deploy_id: &str) -> Result<DeployExecution> {
        let url = self
            .endpoint
            .join(&format!("/api/deploy/offered/{deploy_id}/receipt"));
        let response = send(self.client.get(&url), &url).await?;
        if !response.status().is_success() {
            return Err(http_error(response, &url).await);
        }
        let execution: DeployExecution = json(response, &url, "execution receipt").await?;
        if execution.deploy_id != deploy_id {
            return Err(Error::decode("execution receipt", "deploy ID mismatch"));
        }
        Ok(execution)
    }

    pub async fn get_deploy_block_hash(&self, deploy_id: &str) -> Result<Option<String>> {
        let Some(deploy) = self.get_deploy(deploy_id).await? else {
            return Ok(None);
        };
        deploy
            .get("blockHash")
            .and_then(|v| v.as_str())
            .map(|block_hash| Some(block_hash.to_string()))
            .ok_or_else(|| Error::decode("deploy", "a found deploy carries no blockHash"))
    }

    /// Canonical finalization state of a deploy, from
    /// `/api/deploy-finalization-status/{deploy_sig_hex}`.
    ///
    /// Returns `Ok(None)` on 404: the node does not serve the endpoint, since an
    /// unknown deploy answers 200 `Pending`.
    pub async fn deploy_finalization_status(
        &self,
        deploy_sig_hex: &str,
    ) -> Result<Option<DeployFinalizationStatus>> {
        let url = self
            .endpoint
            .join(&format!("/api/deploy-finalization-status/{deploy_sig_hex}"));
        let response = send(self.client.get(&url), &url).await?;
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(http_error(response, &url).await);
        }
        let mut status: DeployFinalizationStatus =
            json(response, &url, "deploy finalization status").await?;
        if status.state == "Finalized" {
            let block_hash = status.latest_block_hash.as_deref().ok_or_else(|| {
                Error::decode(
                    "deploy finalization status",
                    "finalized state lacks a block hash",
                )
            })?;
            let execution = self.execution_receipt(deploy_sig_hex).await?;
            status.state = match execution.for_block(block_hash)? {
                Some(receipt) if receipt.outcome == "Completed" => "Finalized",
                Some(_) => "Failed",
                None => "Pending",
            }
            .into();
        }
        Ok(Some(status))
    }

    /// The error for an endpoint `feature` that answered 404. A node that
    /// answers `/api/status` is too old to serve `feature`; one that does not
    /// is the wrong endpoint, such as a mistyped base path, and that failure is
    /// returned instead.
    pub(crate) async fn unserved(&self, feature: &'static str, requirement: &'static str) -> Error {
        match self.get_json("/api/status").await {
            Ok(_) => Error::NodeTooOld {
                endpoint: self.endpoint.to_string(),
                feature,
                requirement,
            },
            Err(error) => error,
        }
    }

    /// [`unserved`](Self::unserved) for `/api/deploy-finalization-status`.
    pub(crate) async fn finalization_status_unserved(&self) -> Error {
        self.unserved(
            "/api/deploy-finalization-status",
            "f1r3node-rust v0.4.15 or later",
        )
        .await
    }

    /// Estimate phlogiston cost via `POST /api/estimate-cost`.
    ///
    /// When `deployer` is `Some`, the node executes the term under that identity,
    /// producing an accurate cost for identity-dependent contracts (e.g. vault
    /// transfers). When `None`, the estimate may be significantly lower than the
    /// real deploy cost. With `block_hash`, the estimate runs against that
    /// block's state.
    pub async fn estimate_cost(
        &self,
        term: &str,
        deployer: Option<&str>,
        block_hash: Option<&str>,
    ) -> Result<u64> {
        let mut url = self.endpoint.join("/api/estimate-cost");
        if let Some(block_hash) = block_hash {
            url.push_str(&block_hash_query(block_hash)?);
        }
        let body = EstimateCostRequest { term, deployer };
        let response = send(self.client.post(&url).json(&body), &url).await?;
        if !response.status().is_success() {
            return Err(http_error(response, &url).await);
        }
        let result: EstimateCostResponse = json(response, &url, "cost estimate").await?;
        Ok(result.cost)
    }

    /// Run `term` read-only through `POST /api/explore-deploy`, which only a
    /// read-only node serves.
    ///
    /// A node admits only `api-server.exploratory-deploy-max-concurrent`
    /// exploratory queries and answers the excess with 503 instead of queueing
    /// it, so an occupied slot is retried on [`EXPLORATORY_RETRY_BACKOFF`].
    pub async fn explore_deploy(&self, term: &str) -> Result<ExploratoryValues> {
        self.explore_deploy_at(term, None).await
    }

    async fn explore_deploy_at(
        &self,
        term: &str,
        block_hash: Option<&str>,
    ) -> Result<ExploratoryValues> {
        let url = self.endpoint.join(if block_hash.is_some() {
            "/api/explore-deploy-by-block-hash"
        } else {
            "/api/explore-deploy"
        });
        let mut body = serde_json::json!({ "term": term });
        if let Some(block_hash) = block_hash {
            block_hash_query(block_hash)?;
            body["blockHash"] = block_hash.into();
        }
        let mut backoff = EXPLORATORY_RETRY_BACKOFF.iter();
        loop {
            let response = send(self.client.post(&url).json(&body), &url).await?;
            let status = response.status();
            if status.is_success() {
                return ExploratoryValues::from_node_json(
                    json(response, &url, "exploratory deploy").await?,
                );
            }
            match backoff.next() {
                Some(delay) if status == reqwest::StatusCode::SERVICE_UNAVAILABLE => {
                    tokio::time::sleep(*delay).await;
                }
                _ => return Err(http_error(response, &url).await),
            }
        }
    }

    /// Every block this node holds at its top `heights` heights, including
    /// blocks off the main chain, through `GET /api/blocks/{depth}`.
    ///
    /// The node serves at most `api-server.max-blocks-limit` + 1 heights and
    /// silently serves the most recent ones beyond that, as it does when it
    /// holds nothing older, so the window served is the span of the blocks'
    /// numbers.
    pub async fn recent_blocks(&self, heights: u32) -> Result<Vec<BlockSummary>> {
        if heights == 0 {
            return Err(Error::invalid("heights", "at least one height"));
        }
        let url = self.endpoint.join(&format!("/api/blocks/{}", heights - 1));
        let response = send(self.client.get(&url), &url).await?;
        if !response.status().is_success() {
            return Err(http_error(response, &url).await);
        }
        let blocks: Vec<ListedBlock> = json(response, &url, "blocks").await?;
        Ok(blocks.into_iter().map(|listed| listed.block_info).collect())
    }

    /// The native-token balance of `address`, at `block_hash` or else the last
    /// finalized block, through the native wallet's exploratory query. A
    /// wallet the node cannot look up is an error.
    pub async fn balance(&self, address: &str, block_hash: Option<&str>) -> Result<Balance> {
        crate::vault::validate_address(address)?;
        let term = format!(
            r#"new return, wallet(`rho:rev:wallet`), balanceCh in {{
 wallet!("balance", "{address}", *balanceCh) |
 for (@result <- balanceCh) {{
  match result {{
   (true, balance) => return!(balance)
   (false, reason) => return!(reason)
  }}
 }}
}}"#
        );
        let result = self.explore_deploy_at(&term, block_hash).await?;
        Ok(Balance {
            dust: result.value()?.as_amount()?,
            address: address.to_string(),
            block: result.block,
        })
    }
}

fn block_hash_query(block_hash: &str) -> Result<String> {
    if block_hash.is_empty() || !block_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::invalid(
            "block hash",
            format!("{block_hash:?} is not hex"),
        ));
    }
    Ok(format!("?block_hash={block_hash}"))
}

#[derive(Deserialize)]
struct ListedBlock {
    #[serde(rename = "blockInfo")]
    block_info: BlockSummary,
}

#[derive(Serialize)]
struct EstimateCostRequest<'a> {
    term: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    deployer: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
struct EstimateCostResponse {
    cost: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn native_balance_preserves_the_selected_state_and_exact_amount() {
        let wallet = "1111AtahZeefej4tvVR6ti9TJtv8yxLebT31SCEVDCKMNikBk5r3g";
        for (block_hash, amount) in [(None, 9_007_199_254_740_993u64), (Some("abcd"), 999)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(socket.read_u8().await.unwrap());
                }
                let header = String::from_utf8(header).unwrap();
                let path = if block_hash.is_some() {
                    "/node/api/explore-deploy-by-block-hash"
                } else {
                    "/node/api/explore-deploy"
                };
                assert!(header.starts_with(&format!("POST {path} HTTP/1.1\r\n")));
                let length = header
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap();
                let mut body = vec![0; length];
                socket.read_exact(&mut body).await.unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(
                    body.get("blockHash").and_then(|value| value.as_str()),
                    block_hash
                );
                let term = body["term"].as_str().unwrap();
                assert!(term.contains("rho:rev:wallet"));
                assert!(term.contains(wallet));
                let reply = serde_json::json!({
                    "expr": [{"ExprInt": {"data": amount.to_string()}}],
                    "block": {"blockHash": block_hash.unwrap_or("cdef"), "blockNumber": 4},
                    "cost": 1
                })
                .to_string();
                let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
                socket.write_all(response.as_bytes()).await.unwrap();
            });
            let node =
                NodeHttp::new(Endpoint::parse(&format!("http://{address}/node")).unwrap()).unwrap();
            let balance = node.balance(wallet, block_hash).await.unwrap();
            server.await.unwrap();
            assert_eq!(balance.dust, amount.into());
            assert_eq!(balance.address, wallet);
            assert_eq!(balance.block.hash, block_hash.unwrap_or("cdef"));
            assert_eq!(balance.block.number, 4);
        }
    }

    #[tokio::test]
    async fn submission_keeps_signed_data_and_requires_the_canonical_acknowledgment() {
        use crate::deploy::{DeployOptions, UnsignedDeploy};
        use secp256k1::SecretKey;
        let deploy = UnsignedDeploy::new("Nil", &DeployOptions::default(), 0, "root")
            .unwrap()
            .sign(&SecretKey::from_byte_array([0x42; 32]).unwrap())
            .unwrap();
        for (code, reply, accepted) in [
            (200, deploy.id(), true),
            (200, format!("Success!\nDeployId is: {}", deploy.id()), true),
            (200, "00".repeat(32), false),
            (400, format!("Deploy already known: {}", deploy.id()), true),
            (
                400,
                format!("Deploy already known: {}", "00".repeat(32)),
                false,
            ),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let expected = deploy.proto().clone();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(socket.read_u8().await.unwrap());
                }
                let header = String::from_utf8(header).unwrap();
                assert!(header.starts_with("POST /node/api/deploy HTTP/1.1\r\n"));
                let length = header
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap();
                let mut body = vec![0; length];
                socket.read_exact(&mut body).await.unwrap();
                let body: DeployRequest = serde_json::from_slice(&body).unwrap();
                assert_eq!(DeployData::to_proto(body.to_signed().unwrap()), expected);
                let response = format!("HTTP/1.1 {code} X\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len());
                socket.write_all(response.as_bytes()).await.unwrap();
            });
            let node =
                NodeHttp::new(Endpoint::parse(&format!("http://{address}/node")).unwrap()).unwrap();
            let result = node.submit(&deploy).await;
            server.await.unwrap();
            if accepted {
                assert_eq!(result.unwrap(), deploy.id());
            } else {
                assert!(result.is_err());
            }
        }
    }

    /// An HTTP server answering `/api/status` with `status_code` and every
    /// other path with 404.
    async fn server(status_code: u16) -> NodeHttp {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0u8; 1024];
                let read = socket.read(&mut request).await.unwrap();
                let request = String::from_utf8_lossy(&request[..read]);
                let (code, body) = if request.starts_with("GET /api/status ") {
                    (status_code, "{}")
                } else {
                    (404, "")
                };
                let response = format!(
                    "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });
        NodeHttp::new(Endpoint::parse(&format!("http://127.0.0.1:{port}")).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn a_404_from_a_live_node_means_it_is_too_old() {
        let node = server(200).await;
        assert!(matches!(
            node.unserved("/api/x", "v1").await,
            Error::NodeTooOld {
                feature: "/api/x",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn malformed_inputs_never_reach_the_url() {
        let node = server(200).await;
        let address = "1111AtahZeefej4tvVR6ti9TJtv8yxLebT31SCEVDCKMNikBk5r3g";
        for (address, block_hash) in [
            ("1111AtahZeefej4tvVR6ti9TJtv8yxLebT31SCEVDCKMN/../x", None),
            (address, Some("abcd&x=1")),
            (address, Some("")),
        ] {
            assert!(matches!(
                node.balance(address, block_hash).await,
                Err(Error::InvalidInput { .. })
            ));
        }
        assert!(matches!(
            node.estimate_cost("Nil", None, Some("ab cd")).await,
            Err(Error::InvalidInput { .. })
        ));
    }

    #[tokio::test]
    async fn a_404_from_something_that_is_not_a_node_names_the_endpoint() {
        let node = server(404).await;
        assert!(matches!(
            node.unserved("/api/x", "v1").await,
            Error::Http { status: 404, ref url, .. } if url.ends_with("/api/status")
        ));
    }
}
