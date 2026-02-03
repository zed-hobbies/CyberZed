use crate::{AgentTool, ToolCallEventStream};
use anyhow::Result;
use gpui::{App, SharedString, Task};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub const ASK_CLARIFICATION_TOOL_NAME: &str = "ask_clarification";

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Question {
    pub question: String,
    /// Optional suggested answers for the user to choose from.
    #[serde(default)]
    pub options: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AskClarificationInput {
    /// A list of specific questions to ask the user for clarification.
    pub questions: Vec<Question>,
}

pub struct AskClarificationTool;

impl AgentTool for AskClarificationTool {
    type Input = AskClarificationInput;
    type Output = String;

    fn name() -> &'static str {
        ASK_CLARIFICATION_TOOL_NAME
    }

    fn kind() -> agent_client_protocol::ToolKind {
        agent_client_protocol::ToolKind::Other
    }

    fn initial_title(
        &self,
        _input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        "Asking Clarification".into()
    }

    fn run(
        self: Arc<Self>,
        _input: Self::Input,
        _event_stream: ToolCallEventStream,
        _cx: &mut App,
    ) -> Task<Result<String>> {
        Task::ready(Ok("Questions asked. Waiting for user response.".to_string()))
    }
}
