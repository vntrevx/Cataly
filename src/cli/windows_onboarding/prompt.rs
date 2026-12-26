//! Private CLI → Setup records. Each O carries one localized-label key and the exact
//! stdin reply; Q ends the list and requests input. Even a large catalog fits the
//! existing per-line limit. Neither record ever carries a credential.

use serde::{Deserialize, Serialize};

/// Only this exact OMP catalog entry is Cataly's recommendation.
pub(crate) const RECOMMENDED_CHAT: &str = "openai-codex/gpt-6.2-sol";

#[derive(Serialize, Deserialize)]
pub(crate) struct Choice<T>(pub(crate) Label<T>, pub(crate) T);

#[derive(Serialize, Deserialize)]
pub(crate) enum Label<T> {
    UseOmp,
    SkipOmp,
    KeepChat(T),
    DefaultChat(T),
    Provider(T),
    Login,
    LoginClaude,
    Manual,
    PanelOnly,
    Model,
    Start,
    LeaveOff,
    KeepVoice,
    Codex,
    OpenAi,
    Gemini,
    Off,
    KeepJoin,
    Automatic,
    ManualJoin,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) enum Title {
    LocalOmp,
    DownloadOmp,
    Chat,
    NoAccounts,
    Model,
    StartChat,
    Voice,
    AutoJoin,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) enum Field {
    ChatModel,
    DiscordServer,
    DiscordOwner,
    VoiceChannel,
    DailyMinutes,
    DailySpending,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) enum Credential {
    DiscordToken { rejected: bool },
    OpenAiKey,
    GeminiKey,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) enum Prompt<T> {
    Menu {
        title: Title,
        selected: Option<usize>,
    },
    Field(Field),
    Secret(Credential),
    // The browser callback can finish without a reply to the optional secret field.
    ClaudeCode,
    ClaudeComplete(T),
    Apply {
        yes: T,
        no: T,
        #[serde(default)]
        sets_work_model: bool,
    },
    CodexRequired {
        retry: T,
        skip: T,
    },
    CodexSignIn(T),
    MessageContent(T),
}
