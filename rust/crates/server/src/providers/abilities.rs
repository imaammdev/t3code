//! What agents can do, narrowed to what this server can have them do.

use serde_json::Value;

/// The abilities this server has the commands and the records for. One is added
/// here when its feature is ported; until then no agent is said to have it.
const PORTED: [(&str, &[&str]); 10] = [
    (
        "sessions",
        &[
            "supportsMultipleProviderThreadsPerSession",
            "supportsModelSwitchInSession",
            "supportsRuntimeModeSwitchInSession",
            "pendingRequestsSurviveRestart",
        ],
    ),
    (
        "threads",
        &[
            "canCreateEmptyThread",
            "canReadThreadSnapshot",
            "exposesNativeThreadId",
        ],
    ),
    (
        "turns",
        &[
            "exposesNativeTurnId",
            "emitsTurnStarted",
            "emitsTurnCompleted",
            "supportsInterrupt",
            "supportsActiveSteering",
            "activeSteeringInterruptsTools",
            "activeSteeringDuringCompaction",
            "supportsSteeringByInterruptRestart",
            "supportsQueuedMessages",
        ],
    ),
    (
        "streaming",
        &[
            "streamsAssistantText",
            "streamsReasoning",
            "streamsToolOutput",
            "streamsPlanText",
            "emitsMessageCompleted",
        ],
    ),
    (
        "tools",
        &[
            "exposesToolItemIds",
            "emitsToolStarted",
            "emitsToolCompleted",
            "emitsToolOutput",
        ],
    ),
    (
        "approvals",
        &[
            "supportsCommandApproval",
            "supportsFileReadApproval",
            "supportsFileChangeApproval",
            "supportsApplyPatchApproval",
            "approvalsHaveNativeRequestIds",
            "approvalCallbacksAreLiveOnly",
            "approvalsCanOriginateFromSubagents",
        ],
    ),
    (
        "planning",
        &[
            "emitsPlanUpdated",
            "emitsTodoList",
            "emitsProposedPlan",
            "supportsStructuredQuestions",
            "planDeltasHaveItemIds",
        ],
    ),
    (
        "context",
        &[
            "acceptsSystemContext",
            "acceptsDeveloperContext",
            "acceptsSyntheticUserContext",
            "canConsumeHandoffSummaries",
        ],
    ),
    ("checkpointing", &["appCanCheckpointFilesystem"]),
    ("subagents", &[]),
];

fn is_ported(part: &str, name: &str) -> bool {
    let mut parts = PORTED.iter();
    parts.any(|(known, names)| *known == part && names.contains(&name))
}

/// An agent's abilities without those this server cannot put to use. What is
/// not a yes or no only describes the agent, so it stays.
pub fn ported(abilities: &Value) -> Value {
    let mut abilities = abilities.clone();
    for (part, names) in abilities.as_object_mut().into_iter().flatten() {
        for (name, can) in names.as_object_mut().into_iter().flatten() {
            if *can == true && !is_ported(part, name) {
                *can = false.into();
            }
        }
    }
    abilities
}
