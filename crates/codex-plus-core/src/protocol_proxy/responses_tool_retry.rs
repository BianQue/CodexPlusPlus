use serde_json::Value;

const IMAGE_NAMESPACE: &str = "image_gen";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolRetryAction {
    ReplayImageGen,
    ReplayDeferredTools,
    StripImageGen,
}

impl ToolRetryAction {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::ReplayImageGen => "responses_image_gen_retry",
            Self::ReplayDeferredTools => "responses_defer_loading_retry",
            Self::StripImageGen => "responses_image_gen_stripped",
        }
    }

    fn from_failure(code: Option<&str>, message: Option<&str>) -> Option<Self> {
        if code != Some("invalid_request_error") {
            return None;
        }
        let message = message?;
        if message.contains("Invalid Value: 'tools'.")
            && message.contains("Custom tool 'image_gen.imagegen' is configured as a function with the configured schema")
        {
            Some(Self::ReplayImageGen)
        } else if message.contains("Invalid Value: 'tools.defer_loading'.")
            && message.contains("Deferred tools require tools.tool_search")
        {
            Some(Self::ReplayDeferredTools)
        } else {
            None
        }
    }
}

#[derive(Default)]
enum RetryState {
    #[default]
    Fresh,
    Scheduled(ToolRetryAction, Value),
    ReplayingImageGen,
    Exhausted,
}

#[derive(Default)]
pub(super) struct ResponsesToolRetry {
    candidate: usize,
    state: RetryState,
}

impl ResponsesToolRetry {
    pub(super) fn begin_attempt(&mut self, candidate: usize) -> Option<Value> {
        if self.candidate != candidate {
            self.candidate = candidate;
            self.state = RetryState::Fresh;
        }
        match std::mem::replace(&mut self.state, RetryState::Exhausted) {
            RetryState::Fresh => {
                self.state = RetryState::Fresh;
                None
            }
            RetryState::Scheduled(action, body) => {
                if action == ToolRetryAction::ReplayImageGen {
                    self.state = RetryState::ReplayingImageGen;
                }
                Some(body)
            }
            RetryState::ReplayingImageGen | RetryState::Exhausted => None,
        }
    }

    pub(super) fn can_retry(&self) -> bool {
        matches!(
            self.state,
            RetryState::Fresh | RetryState::ReplayingImageGen
        )
    }

    pub(super) fn prepare(
        &mut self,
        body: &mut Value,
        code: Option<&str>,
        message: Option<&str>,
    ) -> Option<ToolRetryAction> {
        let rejection = ToolRetryAction::from_failure(code, message)?;
        let action = match self.state {
            RetryState::Fresh => rejection,
            RetryState::ReplayingImageGen
                if rejection == ToolRetryAction::ReplayImageGen && strip_image_namespace(body) =>
            {
                ToolRetryAction::StripImageGen
            }
            _ => return None,
        };
        self.state = RetryState::Scheduled(action, std::mem::take(body));
        Some(action)
    }
}

fn is_image_namespace(tool: &Value) -> bool {
    tool.get("type").and_then(Value::as_str) == Some("namespace")
        && tool.get("name").and_then(Value::as_str) == Some(IMAGE_NAMESPACE)
}

fn selects_image_namespace(choice: &Value) -> bool {
    is_image_namespace(choice)
        || match choice.get("type").and_then(Value::as_str) {
            Some("function" | "custom") => match choice.get("namespace").and_then(Value::as_str) {
                Some(namespace) => namespace == IMAGE_NAMESPACE,
                None => choice.get("name").and_then(Value::as_str) == Some("image_gen.imagegen"),
            },
            _ => false,
        }
}

fn strip_image_namespace(body: &mut Value) -> bool {
    let Some(object) = body.as_object_mut() else {
        return false;
    };
    let Some(Value::Array(tools)) = object.get_mut("tools") else {
        return false;
    };
    let before = tools.len();
    tools.retain(|tool| !is_image_namespace(tool));
    if tools.len() == before {
        return false;
    }
    if tools.is_empty() {
        object.remove("tools");
        object.remove("tool_choice");
    } else if let Some(choice) = object.get_mut("tool_choice") {
        let remove_choice = if choice.get("type").and_then(Value::as_str) == Some("allowed_tools")
            && let Some(Value::Array(allowed)) = choice.get_mut("tools")
        {
            let before = allowed.len();
            allowed.retain(|tool| !selects_image_namespace(tool));
            before != 0 && allowed.is_empty()
        } else {
            selects_image_namespace(choice)
        };
        if remove_choice {
            object.remove("tool_choice");
        }
    }
    true
}
