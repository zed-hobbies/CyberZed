use acp_thread::PermissionOptions;
use agent_client_protocol as acp;
use gpui::{App, SharedString, Task};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::{AgentTool, ToolCallEventStream, ToolInput};

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct PlanModule {
    pub name: String,
    pub description: String,
    pub dependencies: Vec<String>,
    /// 模块执行档位：main / subagent_fast / subagent_deep
    #[serde(default)]
    pub execution_tier: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ProposePlanInput {
    /// A detailed explanation of the plan and the reasoning behind it.
    pub thinking: String,
    /// The proposed modules or steps to implement the plan.
    pub proposed_modules: Vec<PlanModule>,
    /// Assessment of potential risks and mitigation strategies.
    pub risk_assessment: String,
}

pub struct ProposePlanTool;

impl AgentTool for ProposePlanTool {
    type Input = ProposePlanInput;
    type Output = String;

    const NAME: &'static str = "propose_plan";

    fn kind() -> acp::ToolKind {
        acp::ToolKind::Other
    }

    fn initial_title(
        &self,
        _input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        "Plan".into()
    }

    fn run(
        self: Arc<Self>,
        input: ToolInput<Self::Input>,
        event_stream: ToolCallEventStream,
        cx: &mut App,
    ) -> Task<Result<Self::Output, Self::Output>> {
        cx.spawn(async move |cx| {
            let input = input
                .recv()
                .await
                .map_err(|e| format!("Failed to receive tool input: {e}"))?;
            if input.proposed_modules.is_empty() {
                return Err(
                    "No plan modules were provided. Please propose at least one module."
                        .to_string(),
                );
            }

            let markdown = render_plan_markdown(&input);
            event_stream.update_fields(
                acp::ToolCallUpdateFields::new()
                    .title("Plan (awaiting approval)")
                    .content(vec![acp::ToolCallContent::Content(acp::Content::new(
                        markdown,
                    ))]),
            );

            let options = PermissionOptions::Flat(vec![
                acp::PermissionOption::new(
                    acp::PermissionOptionId::new("build_plan"),
                    "Build Plan",
                    acp::PermissionOptionKind::AllowOnce,
                ),
                acp::PermissionOption::new(
                    acp::PermissionOptionId::new("revise_plan"),
                    "Revise Plan",
                    acp::PermissionOptionKind::AllowOnce,
                ),
            ]);

            let choice_task =
                cx.update(|cx| event_stream.request_user_choice("Approve this plan?", options, cx));
            let event_stream = event_stream.clone();

            let choice = choice_task
                .await
                .map_err(|e| format!("Failed to receive plan approval: {e}"))?;

            match choice.0.as_ref() {
                "build_plan" => {
                    event_stream.update_fields(
                        acp::ToolCallUpdateFields::new().title("Plan approved"),
                    );
                    Ok("Plan approved. Proceed with execution.".to_string())
                }
                "revise_plan" => {
                    event_stream.update_fields(
                        acp::ToolCallUpdateFields::new().title("Plan revision requested"),
                    );
                    Ok("Plan revision requested by the user. Return to consultation; do NOT execute."
                        .to_string())
                }
                other => Ok(format!(
                    "User selected `{other}`. Return to consultation; do NOT execute until approved."
                )),
            }
        })
    }
}

fn render_plan_markdown(input: &ProposePlanInput) -> String {
    fn escape_markdown_fence(text: &str) -> String {
        text.replace("```", "`\u{200B}``")
    }

    fn as_blockquote(text: &str) -> String {
        let mut out = String::new();
        for line in text.lines() {
            out.push_str("> ");
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    let mut markdown = String::new();
    markdown.push_str("## Proposed Modules\n\n");

    for module in &input.proposed_modules {
        let tier = module
            .execution_tier
            .as_deref()
            .filter(|tier| !tier.trim().is_empty())
            .unwrap_or("main");

        markdown.push_str(&format!(
            "- **{}** (`{}`)\n",
            escape_markdown_fence(&module.name),
            escape_markdown_fence(tier)
        ));

        if !module.description.trim().is_empty() {
            markdown.push_str(&format!(
                "  - {}\n",
                escape_markdown_fence(module.description.trim())
            ));
        }

        if !module.dependencies.is_empty() {
            let deps = module
                .dependencies
                .iter()
                .map(|d| format!("`{}`", escape_markdown_fence(d)))
                .collect::<Vec<_>>()
                .join(", ");
            markdown.push_str(&format!("  - deps: {deps}\n"));
        }
    }

    if !input.thinking.trim().is_empty() {
        markdown.push_str("\n## Rationale\n\n");
        markdown.push_str(&as_blockquote(&escape_markdown_fence(
            input.thinking.trim(),
        )));
    }

    if !input.risk_assessment.trim().is_empty() {
        markdown.push_str("\n## Risks\n\n");
        markdown.push_str(&as_blockquote(&escape_markdown_fence(
            input.risk_assessment.trim(),
        )));
    }

    markdown.push_str("\n---\n\nSelect **Build Plan** to approve and start execution.");

    markdown
}
