//! Proxy mode: our tools and somebody else's, with their results compressed.
//!
//! The HTTP proxy compresses what an agent's client sends. Some clients cannot
//! be pointed at it — Claude Desktop's Chat tab among them — and intercepting
//! their inference would buy nothing anyway, because their conversation lives
//! on the server and the request carries a message and an id.
//!
//! What such a client does carry in bulk is **tool results**, and those are
//! machine-facing in exactly the way tool output in a coding agent is.
//! Compressing them needs no private API and touches nothing a person reads.
//!
//! The shape:
//!
//! ```text
//! client
//!   ├─ tools/list ... ours first, then each fronted server's, prefixed
//!   └─ tools/call
//!        ├─ ours .... handled locally; retrieve never leaves the process
//!        └─ theirs .. forwarded verbatim, and the result's text blocks
//!                     passed through the engine on the way back
//! ```
//!
//! Only the response direction is touched. Arguments are forwarded byte for
//! byte, because a server that validates them strictly must see what the model
//! actually sent.
//!
//! Server-held history, which is what makes intercepting such a client
//! pointless, works in favour of this: the elided result is what the server
//! stores, so every later turn pays the reduced price.

mod child;
mod merge;
mod route;

pub use child::{FRONTED_MARKER, Upstream, UpstreamError, is_fronted};

use std::sync::Arc;

use kompressor_core::{AppCore, RequestInfo};
use kompressor_stats::events::Surface;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
    PaginatedRequestParams, ServerConfig,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler};

use crate::handler::KompressorTools;

const DISCOVERY_LIMIT: usize = 8;

// Keep the futures inside the caller. Dropping a listing releases both
// active permits and queued requests, including on protocol cancellation.
async fn discover<F: Future>(slots: &tokio::sync::Semaphore, requests: Vec<F>) -> Vec<F::Output> {
    use futures_util::{StreamExt, stream};
    let mut answers = stream::iter(requests.into_iter().enumerate())
        .map(|(index, request)| async move {
            let _slot = slots
                .acquire()
                .await
                .expect("discovery semaphore stays open");
            (index, request.await)
        })
        .buffer_unordered(DISCOVERY_LIMIT)
        .collect::<Vec<_>>()
        .await;
    answers.sort_unstable_by_key(|(index, _)| *index);
    answers.into_iter().map(|(_, answer)| answer).collect()
}

/// Our tools plus the servers we front.
pub struct ProxyTools {
    local: KompressorTools,
    core: Arc<AppCore>,
    upstreams: Vec<Upstream>,
    names: Vec<String>,
    discovery: tokio::sync::Semaphore,
}

impl ProxyTools {
    /// Connect to every configured server.
    ///
    /// A server that cannot be reached is logged and skipped rather than
    /// refused: one broken entry in a list of five should cost its own tools,
    /// not the other four and ours.
    ///
    /// A name already taken by an earlier entry is skipped the same way, before
    /// anything is spawned, whether or not that earlier entry was fronted: which
    /// one serves a name must not depend on which happened to start.
    pub async fn connect(
        local: KompressorTools,
        core: Arc<AppCore>,
        configs: &[kompressor_core::config::McpServerConfig],
    ) -> Self {
        let mut upstreams = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for config in configs {
            let name = config.name.trim();
            if !name.is_empty() && !seen.insert(name) {
                let error = UpstreamError::Duplicate {
                    name: name.to_string(),
                };
                tracing::warn!(%error, "mcp server not fronted");
                continue;
            }
            match Upstream::connect(config).await {
                Ok(upstream) => {
                    tracing::info!(server = %upstream.name, compress = upstream.compress, "fronting mcp server");
                    upstreams.push(upstream);
                }
                Err(error) => tracing::warn!(%error, "mcp server not fronted"),
            }
        }
        let names = upstreams.iter().map(|u| u.name.clone()).collect();
        ProxyTools {
            local,
            core,
            upstreams,
            names,
            discovery: tokio::sync::Semaphore::new(DISCOVERY_LIMIT),
        }
    }

    /// How many servers are actually being fronted.
    pub fn fronted(&self) -> usize {
        self.upstreams.len()
    }

    /// Compress the text blocks of a result, leaving everything else alone.
    ///
    /// Images and binary resources pass through untouched: there is nothing the
    /// engine does to a PNG except make it larger. A block below the
    /// configured threshold comes back byte-identical, so this is safe to run
    /// over every text block rather than guessing which are worth it.
    async fn compress_result(
        &self,
        server: &str,
        mut result: CallToolResult,
        context: &RequestContext<RoleServer>,
    ) -> CallToolResult {
        let Ok(identity) = self.local.identity(context) else {
            // Without an identity there is no tenant to scope fragments to, and
            // an unscoped fragment is worse than an uncompressed result.
            return result;
        };
        let options = self.core.options_for(&identity, None);
        let request_id = KompressorTools::request_id(context);

        for block in result.content.iter_mut() {
            let ContentBlock::Text(text) = block else {
                continue;
            };
            let core = self.core.clone();
            let identity = identity.clone();
            let options = options.clone();
            let request_id = request_id.clone();
            let before = text.text.clone();
            let compressed = tokio::task::spawn_blocking(move || {
                core.compress_raw(
                    &identity,
                    &before,
                    None,
                    &RequestInfo {
                        request_id: &request_id,
                        api_family: Some("mcp-proxy"),
                        ..Default::default()
                    },
                    &options,
                    Surface::Mcp,
                )
            })
            .await;
            match compressed {
                Ok((content, outcome)) => {
                    if content.len() < text.text.len() {
                        tracing::debug!(
                            server = %server,
                            before = text.text.len(),
                            after = content.len(),
                            "compressed a tool result"
                        );
                        let _ = outcome;
                        text.text = content;
                    }
                }
                Err(error) => {
                    // A panicked blocking task must not lose the result the
                    // model asked for.
                    tracing::warn!(server = %server, %error, "compression failed; forwarding as-is");
                }
            }
        }
        result
    }
}

impl ServerHandler for ProxyTools {
    fn get_info(&self) -> ServerConfig {
        self.local.get_info()
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let cancellation = context.ct.clone();
        let requests = self.upstreams.iter().map(Upstream::tools).collect();
        let (mine, answers) = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Err(ErrorData::internal_error("tool listing cancelled", None)),
            result = async {
                let mine = self.local.list_tools(request, context).await?;
                Ok::<_,ErrorData>((mine,discover(&self.discovery, requests).await))
            } => result?,
        };
        let fronted = self
            .upstreams
            .iter()
            .zip(answers)
            .map(|(upstream, tools)| merge::qualify_tools(&upstream.name, tools))
            .collect();
        Ok(ListToolsResult {
            tools: merge::merge(mine.tools, fronted),
            ..Default::default()
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let Some((server, tool)) = route::split(&request.name, &self.names) else {
            // No known prefix: one of ours. Retrieve in particular must never
            // be forwarded -- the fragments live in this process.
            return self.local.call_tool(request, context).await;
        };
        let Some(upstream) = self.upstreams.iter().find(|u| u.name == server) else {
            return Err(ErrorData::invalid_params(
                format!("no mcp server named {server:?}"),
                None,
            ));
        };

        // Raced against the client's cancel, as `list_tools` is. rmcp does not
        // drop a handler on `notifications/cancelled`, it only fires this
        // token, and a call has no timeout of its own: left unwatched, a call
        // whose answer never arrives -- a server that hangs, or a result line
        // past the transport's limit, which is discarded in silence -- parks
        // this task for the life of the session, and the cancel the client
        // sent to end it does nothing. Dropping the call is also what sends
        // the cancel on to the server behind it.
        let cancellation = context.ct.clone();
        let answer = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return Err(ErrorData::internal_error(
                    format!("call to {:?} cancelled", request.name),
                    None,
                ));
            }
            answer = upstream.call(tool, request.arguments) => answer,
        };
        match answer {
            Ok(result) => {
                if upstream.compress {
                    Ok(self.compress_result(server, result, &context).await.into())
                } else {
                    Ok(result.into())
                }
            }
            // The server's failure is reported to the model as a tool error
            // rather than as a protocol error, so the conversation continues
            // and the model can say what went wrong.
            Err(reason) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "mcp server {server:?} could not run {tool:?}: {reason}"
            ))])
            .into()),
        }
    }
}

#[cfg(test)]
mod discovery_tests {
    use super::*;
    #[tokio::test]
    async fn queued_requests_get_their_full_deadline_and_start_together() {
        let slots = tokio::sync::Semaphore::new(0);
        let barrier = tokio::sync::Barrier::new(2);
        let calls = (0..2)
            .map(|_| async {
                tokio::time::timeout(std::time::Duration::from_millis(100), barrier.wait())
                    .await
                    .is_ok()
            })
            .collect();
        let mut listing = Box::pin(discover(&slots, calls));
        assert!(futures_util::poll!(&mut listing).is_pending());
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        slots.add_permits(2);
        assert_eq!(listing.await, [true, true]);
    }

    #[tokio::test]
    async fn concurrent_listings_share_slots_and_release_them_on_cancel() {
        let slots = tokio::sync::Semaphore::new(DISCOVERY_LIMIT);
        let waiting = |n| (0..n).map(|_| std::future::pending::<()>()).collect();
        let mut first = Box::pin(discover(&slots, waiting(2)));
        let mut second = Box::pin(discover(&slots, waiting(20)));
        assert!(futures_util::poll!(&mut first).is_pending());
        assert_eq!(slots.available_permits(), DISCOVERY_LIMIT - 2);
        assert!(futures_util::poll!(&mut second).is_pending());
        assert_eq!(slots.available_permits(), 0);
        drop(second);
        assert_eq!(slots.available_permits(), DISCOVERY_LIMIT - 2);
        drop(first);
        assert_eq!(slots.available_permits(), DISCOVERY_LIMIT);
        let result = discover(
            &slots,
            (0..20)
                .map(|i| async move {
                    if i == 0 {
                        tokio::task::yield_now().await;
                    }
                    i
                })
                .collect(),
        )
        .await;
        assert_eq!(result, (0..20).collect::<Vec<_>>());
    }
}
