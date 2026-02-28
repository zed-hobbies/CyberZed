use agent_client_protocol as acp;
use gpui::{App, SharedString, Task};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::{AgentTool, ToolCallEventStream, ToolInput};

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

    const NAME: &'static str = "ask_clarification";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Other
    }

    fn initial_title(
        &self,
        _input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        "Clarification".into()
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        cx.spawn(async move |_cx| {
            let input = input
                .recv()
                .await
                .map_err(|e| format!("Failed to receive tool input: {e}"))?;
            if input.questions.is_empty() {
                return Err("No clarification questions were provided.".to_string());
            }

            let markdown = render_questions_markdown(&input.questions);
            event_stream.update_fields(acp::ToolCallUpdateFields::new().content(vec![
                acp::ToolCallContent::Content(acp::Content::new(markdown)),
            ]));

            Ok("Clarification requested. Waiting for the user to respond.".to_string())
        })
    }
}

fn render_questions_markdown(questions: &[Question]) -> String {
    fn escape_markdown_fence(text: &str) -> String {
        text.replace("```", "`\u{200B}``")
    }

    let mut markdown = String::new();
    markdown.push_str("## Questions\n\n");

    for (index, question) in questions.iter().enumerate() {
        markdown.push_str(&format!(
            "{}. {}\n",
            index + 1,
            escape_markdown_fence(&question.question)
        ));
        if !question.options.is_empty() {
            for option in &question.options {
                markdown.push_str(&format!("   - {}\n", escape_markdown_fence(option)));
            }
        }
        markdown.push('\n');
    }

    markdown
}
