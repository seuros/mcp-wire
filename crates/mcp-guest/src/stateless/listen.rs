use std::sync::Arc;
use std::sync::Weak;
use std::time::Duration;

use mcp_wire::protocol::types::SubscriptionFilter;
use mcp_wire::protocol::types::SubscriptionParams;
use rama::telemetry::tracing;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;

use super::Listening;
use super::stamp;
use crate::backoff::draw;
use crate::backoff::reconnect_retry;
use crate::error::GuestError;
use crate::protocol::ErrorCode;
use crate::protocol::ServerCapabilities;
use crate::session::RuntimeCommand;
use crate::session::SharedState;
use crate::transport::RequestLifetime;

pub(crate) fn spawn(
    shared: Weak<SharedState>,
    commands: mpsc::WeakSender<RuntimeCommand>,
    reconnect_delay: Duration,
) {
    tokio::spawn(async move {
        run(&shared, commands, reconnect_delay).await;
        if let Some(shared) = shared.upgrade() {
            settle(&shared, |state| state.closed = true).await;
        }
    });
}

fn filter(
    capabilities: &ServerCapabilities,
    subscriptions: &super::Subscriptions,
) -> SubscriptionFilter {
    SubscriptionFilter {
        tools_list_changed: capabilities
            .tools
            .as_ref()
            .is_some_and(|tools| tools.list_changed == Some(true)),
        prompts_list_changed: capabilities
            .prompts
            .as_ref()
            .is_some_and(|prompts| prompts.list_changed == Some(true)),
        resources_list_changed: capabilities
            .resources
            .as_ref()
            .is_some_and(|resources| resources.list_changed == Some(true)),
        resource_subscriptions: subscriptions.keys().cloned().collect(),
    }
}

fn is_final(error: &GuestError) -> bool {
    matches!(
        error,
        GuestError::Disconnected
            | GuestError::Server {
                code: ErrorCode::METHOD_NOT_FOUND,
                ..
            }
    )
}

fn publish(listening: &watch::Sender<Listening>, next: Listening) {
    listening.send_modify(|state| {
        *state = Listening {
            epoch: state.epoch + 1,
            ..next
        };
    });
}

async fn settle(shared: &SharedState, change: impl FnOnce(&mut Listening)) {
    let Some(stateless) = &shared.stateless else {
        return;
    };
    stateless.listening.send_modify(|state| {
        state.epoch += 1;
        state.request = None;
        state.granted = None;
        state.asked = SubscriptionFilter::default();
        change(state);
    });
    shared.invalidate_lists().await;
}

async fn run(
    shared: &Weak<SharedState>,
    commands: mpsc::WeakSender<RuntimeCommand>,
    reconnect_delay: Duration,
) {
    let Some(mut backoff) = reconnect_retry(reconnect_delay) else {
        return;
    };
    let Some((mut subscriptions, mut listening, reopen)) = shared.upgrade().and_then(|shared| {
        let stateless = shared.stateless.as_ref()?;
        Some((
            stateless.subscriptions.subscribe(),
            stateless.listening.subscribe(),
            Arc::clone(&stateless.reopen),
        ))
    }) else {
        return;
    };
    loop {
        let opened = shared.upgrade().and_then(|shared| {
            let stateless = shared.stateless.as_ref()?;
            let asked = filter(
                &shared.info.capabilities,
                &subscriptions.borrow_and_update(),
            );
            let meta = shared.extra_meta("subscriptions/listen");
            if asked == SubscriptionFilter::default() {
                let idle = Listening {
                    granted: Some(asked),
                    meta,
                    ..Listening::default()
                };
                publish(&stateless.listening, idle);
                return Some(None);
            }
            let request_id = shared.next_request_id();
            let params = serde_json::json!(SubscriptionParams {
                notifications: asked.clone(),
            });
            let params = stamp(Some(params), meta.clone(), stateless.meta());
            let open = Listening {
                request: Some(request_id.clone()),
                asked,
                meta,
                ..Listening::default()
            };
            publish(&stateless.listening, open);
            Some(Some((request_id, params)))
        });
        let Some(opened) = opened else {
            return;
        };
        let Some((request_id, params)) = opened else {
            tokio::select! {
                changed = subscriptions.changed() => {
                    if changed.is_err() {
                        return;
                    }
                }
                () = reopen.notified() => {}
            }
            continue;
        };
        let (response_tx, mut response_rx) = oneshot::channel();
        let lifetime = Arc::new(RequestLifetime::default());
        let request = RuntimeCommand::Request {
            request_id: request_id.clone(),
            method: "subscriptions/listen".to_owned(),
            params,
            response_tx,
            span: tracing::Span::none(),
            lifetime: Arc::clone(&lifetime),
        };
        let Some(sender) = commands.upgrade() else {
            return;
        };
        if sender.send(request).await.is_err() {
            return;
        }
        drop(sender);
        let ended = loop {
            tokio::select! {
                result = &mut response_rx => break Some(result),
                changed = listening.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    if listening.borrow_and_update().granted.is_some() {
                        backoff.succeeded();
                    }
                }
                changed = subscriptions.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    break None;
                }
                () = reopen.notified() => {
                    let Some(shared) = shared.upgrade() else {
                        return;
                    };
                    if shared.extra_meta("subscriptions/listen") != listening.borrow().meta {
                        break None;
                    }
                }
            }
        };
        let Some(shared) = shared.upgrade() else {
            return;
        };
        settle(&shared, |_| {}).await;
        match ended {
            None => {
                lifetime.abandon();
                shared.cancel(request_id, Some("subscriptions changed".to_owned()));
                continue;
            }
            Some(Err(_)) => return,
            Some(Ok(Err(error))) if is_final(&error) => {
                tracing::debug!(%error, "subscription stream unavailable");
                return;
            }
            Some(Ok(Err(error))) => tracing::warn!(%error, "subscription stream failed"),
            Some(Ok(Ok(_))) => tracing::debug!("subscription stream closed by the server"),
        }
        drop(shared);
        let Ok(delay) = backoff.failed(draw()) else {
            return;
        };
        tokio::time::sleep(delay).await;
    }
}
