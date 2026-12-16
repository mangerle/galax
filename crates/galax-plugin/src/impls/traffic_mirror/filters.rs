use super::*;
use crate::context::RequestInfo;
use crate::traits::{
    GatewayPlugin, HookOutput, PluginAction, PluginErrorPolicy, PluginPhase, PluginPhases,
};
use http::HeaderMap;
use pingora::proxy::Session;
use rand::random_range;
use std::str::FromStr;

impl GatewayPlugin for TrafficMirrorPlugin {
    fn name(&self) -> &'static str {
        META.name
    }

    fn phases(&self) -> PluginPhases {
        if self.mirror_body {
            PluginPhases::REQUEST_FILTER | PluginPhases::REQUEST_BODY_FILTER
        } else {
            PluginPhases::REQUEST_FILTER
        }
    }

    fn error_policy(&self, phase: PluginPhase) -> PluginErrorPolicy {
        match phase {
            PluginPhase::RequestFilter | PluginPhase::RequestBodyFilter => {
                PluginErrorPolicy::FailOpen
            }
            _ => phase.default_error_policy(),
        }
    }

    fn attach_build_context(&self, context: &PluginBuildContext) {
        if let Some(resolver) = context.service_resolver() {
            let _ = self.resolver.set(resolver);
        }
        self.body_budget.set(context.body_budget());
    }

    fn request_filter<'a>(
        &'a self,
        session: &'a mut Session,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            if ctx.is_websocket() || !self.should_sample() {
                return Ok(PluginAction::Continue);
            }
            let Some(request) = self.build_mirror_request(session) else {
                return Ok(PluginAction::Continue);
            };
            let Some(permit) = self.try_acquire_mirror_permit(&request.target_url) else {
                return Ok(PluginAction::Continue);
            };
            let headers = self.build_mirror_headers(&session.req_header().headers);
            if self.mirror_body && request.has_body {
                ctx.set_state(self.pending_state(permit, request, headers));
            } else {
                self.spawn_send(MirrorSendRequest {
                    shutdown: self.shutdown.clone(),
                    permit,
                    timeout: self.timeout,
                    method: request.method,
                    target_url: request.target_url,
                    headers,
                    body: None,
                    body_reservation: None,
                });
            }
            Ok(PluginAction::Continue)
        })())
    }

    fn request_body_filter<'a>(
        &'a self,
        _session: &'a mut Session,
        body: &'a mut Option<Bytes>,
        end_of_stream: bool,
        ctx: &'a mut PluginCtx,
    ) -> HookOutput<'a, PluginAction> {
        HookOutput::Ready((|| -> crate::PluginResult<PluginAction> {
            let Some(state) = ctx.get_state_mut::<MirrorPendingState>() else {
                return Ok(PluginAction::Continue);
            };
            match state.collector.tap_chunk(body.as_ref(), end_of_stream) {
                BufferResult::Buffering => {}
                BufferResult::BudgetExhausted => {
                    log::debug!("流量镜像全局 Body 缓冲内存配额耗尽, 放弃本次镜像并释放并发信号量");
                    let _ = ctx.take_state::<MirrorPendingState>();
                }
                BufferResult::Exceeded { current_len, limit } => {
                    log::debug!(
                        "流量镜像请求体累计 [{}] 超出 body_limit [{} 字节], 放弃本次镜像并释放并发信号量",
                        current_len,
                        limit
                    );
                    let _ = ctx.take_state::<MirrorPendingState>();
                }
                BufferResult::Completed(collected) => {
                    if let Some(state) = ctx.take_state::<MirrorPendingState>() {
                        self.spawn_send(state.into_send_request(Some(collected)));
                    }
                }
            }
            Ok(PluginAction::Continue)
        })())
    }
}

struct MirrorRequestPlan {
    method: reqwest::Method,
    target_url: String,
    has_body: bool,
}

impl TrafficMirrorPlugin {
    fn should_sample(&self) -> bool {
        self.sample_rate >= 1.0 || random_range(0.0..1.0) < self.sample_rate
    }

    fn build_mirror_request(&self, session: &Session) -> Option<MirrorRequestPlan> {
        let request = session.req_header();
        let method = reqwest::Method::from_str(request.method.as_str()).ok()?;
        let path_and_query = request
            .uri
            .path_and_query()
            .map(|value| value.as_str())
            .unwrap_or_else(|| request.uri.path());
        let target_url = self.build_target_url(path_and_query).or_else(|| {
            log::debug!("流量镜像未解析到可用健康实例，跳过本次镜像");
            None
        })?;
        Some(MirrorRequestPlan {
            method,
            target_url,
            has_body: matches!(
                request.method,
                http::Method::POST | http::Method::PUT | http::Method::PATCH
            ),
        })
    }

    fn try_acquire_mirror_permit(&self, target_url: &str) -> Option<OwnedSemaphorePermit> {
        match self.semaphore.clone().try_acquire_owned() {
            Ok(permit) => Some(permit),
            Err(_) => {
                log::debug!("流量镜像并发任务达到上限, 跳过本次镜像请求: {}", target_url);
                None
            }
        }
    }

    fn pending_state(
        &self,
        permit: OwnedSemaphorePermit,
        request: MirrorRequestPlan,
        headers: HeaderMap,
    ) -> MirrorPendingState {
        MirrorPendingState {
            permit,
            timeout: self.timeout,
            target_url: request.target_url,
            method: request.method,
            headers,
            collector: BodyBufferCollector::with_budget(self.body_limit, self.body_budget.get()),
            shutdown: self.shutdown.clone(),
        }
    }
}

impl MirrorPendingState {
    fn into_send_request(self, body: Option<Bytes>) -> MirrorSendRequest {
        let body_reservation = body.as_ref().map(|_| self.collector.into_reservation());
        MirrorSendRequest {
            shutdown: self.shutdown,
            permit: self.permit,
            timeout: self.timeout,
            method: self.method,
            target_url: self.target_url,
            headers: self.headers,
            body,
            body_reservation,
        }
    }
}
