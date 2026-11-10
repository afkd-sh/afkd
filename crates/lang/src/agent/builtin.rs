//! The declarations of the agent kinds afkd compiles in: the one place outside the tests
//! where lang names them.

use super::{AgentDecl, AgentSetting, Bypass, SettingType};

/// The types an agent package gives its kind: a reference to an agent of it, a
/// conversation with one (§9.5), the `.err` of a failed call, and the enum of its `effort`
/// words (§9.2).
const TYPES: &[&str] = &["Agent", "Session", "Error", "Effort"];

/// Claude Code.
const CLAUDE: AgentDecl = AgentDecl {
    path: "agent:claude",
    kind: "claude",
    types: TYPES,
    settings: &[
        AgentSetting {
            name: "model",
            ty: SettingType::Str,
        },
        AgentSetting {
            name: "effort",
            ty: SettingType::Words(&["low", "medium", "high", "xhigh", "max"]),
        },
        AgentSetting {
            name: "permission_mode",
            ty: SettingType::Words(&[
                "accept_edits",
                "auto",
                "bypass_permissions",
                "dont_ask",
                "manual",
                "plan",
            ]),
        },
        AgentSetting {
            name: "allow",
            ty: SettingType::StrList,
        },
        AgentSetting {
            name: "deny",
            ty: SettingType::StrList,
        },
    ],
    session: true,
    reply: true,
    spend: &["cost", "turns", "duration"],
    // Claude's `permission_mode` spellings for v2's words; `auto`, `manual` and `plan` are
    // the same in both. No other claude key takes these words.
    words: &[
        ("accept_edits", "acceptEdits"),
        ("bypass_permissions", "bypassPermissions"),
        ("dont_ask", "dontAsk"),
    ],
    rules: true,
    bypass: Some(Bypass {
        setting: "permission_mode",
        word: "bypass_permissions",
    }),
    tools: true,
};

/// Codex.
const CODEX: AgentDecl = AgentDecl {
    path: "agent:codex",
    kind: "codex",
    types: TYPES,
    settings: &[
        AgentSetting {
            name: "model",
            ty: SettingType::Str,
        },
        AgentSetting {
            name: "effort",
            ty: SettingType::Words(&["minimal", "low", "medium", "high", "xhigh"]),
        },
    ],
    session: true,
    reply: true,
    spend: &["turns", "duration"],
    words: &[],
    rules: false,
    bypass: None,
    tools: true,
};

/// The compiled-in agent kinds, in the collection's order.
pub(super) static BUILTIN: [AgentDecl; 2] = [CLAUDE, CODEX];
