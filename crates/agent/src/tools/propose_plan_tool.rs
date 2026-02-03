use crate::{AgentTool, ToolCallEventStream};
use anyhow::Result;
use gpui::{App, SharedString, Task};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

pub const PROPOSE_PLAN_TOOL_NAME: &str = "propose_plan";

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

    fn name() -> &'static str {
        PROPOSE_PLAN_TOOL_NAME
    }

    fn kind() -> agent_client_protocol::ToolKind {
        // We use 'Other' as this is a custom interaction tool, not a direct file/terminal edit.
        // It requires user interaction (clicking Build), similar to confirmation.
        agent_client_protocol::ToolKind::Other
    }

    fn initial_title(
        &self,
        _input: Result<Self::Input, serde_json::Value>,
        _cx: &mut App,
    ) -> SharedString {
        "Proposing Plan".into()
    }

    fn run(
        self: Arc<Self>,
        _input: Self::Input,
        _event_stream: ToolCallEventStream,
        _cx: &mut App,
    ) -> Task<Result<String>> {
        // This tool doesn't "run" in the traditional sense immediately.
        // It presents a UI to the user. The "Build" button in the UI will
        // trigger the completion of this tool call.
        //
        // However, the current AgentTool trait expects `run` to return a Task that resolves
        // when the tool is done.
        //
        // For `ProposePlan`, we want to suspend execution until the user interacts.
        // This is similar to `WaitingForConfirmation` status in `AcpThread`.
        //
        // Strategy:
        // 1. The tool is called by the Agent.
        // 2. We return a Task that waits for a signal from the UI.
        // 3. The UI renders the Plan Card based on the `ProposePlanInput`.
        // 4. When user clicks "Build", we resolve the Task with "Plan Approved".
        //
        // BUT: The current `AgentTool::run` signature returns `Task<Result<String>>`.
        // If we want to wait for user input, we might need a channel or similar mechanism
        // passed via `ToolCallEventStream` or handled via `status`.
        //
        // Actually, `ToolCallEventStream` has `cancelled_by_user`. We might need something like
        // `approved_by_user` or just use the `ToolCallAuthorization` flow but customized.
        //
        // Let's look at how `ToolCallAuthorization` works. It suspends the tool *before* `run` is called
        // if permission is needed. Here we want the tool to *run* (show UI) and then wait.
        //
        // Simpler approach for V1:
        // The `run` method just returns a placeholder string immediately, BUT we update the
        // `ToolCall` status to a custom state or use the `WaitingForConfirmation` mechanism manually?
        //
        // No, `WaitingForConfirmation` prevents `run` from being called.
        //
        // Let's make `run` wait indefinitely until the UI sends a signal.
        // We can use `ToolCallEventStream` to listen for a custom event if we extend it,
        // or we can use a global registry of pending plans.
        //
        // Better yet: The `ProposePlan` tool effectively *is* the UI interaction.
        // The `run` method can just return "Plan presented to user. Waiting for approval..."
        // and we handle the "Build" click by sending a *new* user message "Build it!"
        // which prompts the Agent to proceed.
        //
        // This fits the "Chat" model better:
        // Agent: "Here is the plan [ProposePlanTool]" (Tool Output: "Plan displayed")
        // User: [Clicks Build] -> Sends "Plan Approved. Proceed."
        // Agent: "Okay, starting..."
        //
        // So `run` can just return a success message immediately, and the UI
        // renders the *Input* of the tool call as the interactive card.

        Task::ready(Ok("Plan proposed. Waiting for user approval.".to_string()))
    }
}
