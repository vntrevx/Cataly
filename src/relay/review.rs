//! An external reviewer reads the original Discord conversation. Do not mirror its messages
//! into another inbox. Only the owner can explicitly address Cataly or change that assignment.

use super::Inbound;
use crate::config::Language;
use crate::store::Store;
use crate::store::relay::{RelayDone, RelayWrite, ReviewRoute};

pub(super) enum Route {
    Normal,
    External,
    Receipt(String),
    Addressed(String),
}

/// Names in quoted cards, mentions of a shared bot account and a short approval do not
/// address the lead. The rest of the request is for OMP to interpret, not a keyword list.
pub(crate) fn addressed(text: &str) -> bool {
    let text = text.trim_start();
    if let Some(words) = text.strip_prefix("카탈리야 ") {
        return !words.trim().is_empty();
    }
    text.split_once([',', ':', '，', '：'])
        .is_some_and(|(name, words)| {
            let name = name.trim_end();
            (name.eq_ignore_ascii_case("Cataly") || matches!(name, "카탈리" | "카탈리야"))
                && !words.trim().is_empty()
        })
}

fn receipt(room: &str, external: bool, language: Language) -> String {
    match (external, language) {
        (true, Language::English) => format!(
            "Cataly leaves reviews in <#{room}> and its ordinary threads for the external reviewer to read directly. No copying or new work. Other sessions are unchanged; an external publisher may still post under the same bot name. Start with ‘Cataly, …’ to send just that request to Cataly. Use `!review cataly` to restore normal routing for future messages."
        ),
        (true, Language::Korean) => format!(
            "<#{room}> 및 그 아래 일반 스레드의 리뷰는 외부 담당자가 직접 읽도록 둡니다. 카탈리는 복사하거나 새 작업을 시작하지 않습니다. 다른 세션은 그대로이며 외부 게시자는 같은 봇 이름으로 계속 게시할 수 있습니다. ‘카탈리야, …’로 시작하면 그 요청만 카탈리에 전달됩니다. 이후 메시지를 기본 경로로 돌리려면 `!review cataly`를 쓰세요."
        ),
        (false, Language::English) => format!(
            "Cataly uses normal routing for new messages in <#{room}> and its ordinary threads. No replay. This does not stop external publishers."
        ),
        (false, Language::Korean) => format!(
            "<#{room}> 및 그 아래 일반 스레드의 새 메시지는 카탈리의 기본 경로를 따릅니다. 이전 리뷰는 재전달하지 않으며 외부 게시자를 중단하지 않습니다."
        ),
    }
}

async fn set(store: &Store, room: &str, seq: i64, external: bool) -> Result<bool, String> {
    let route = ReviewRoute {
        room: room.into(),
        seq,
        external,
    };
    let done = store
        .relay(RelayWrite::DiscordReview(route))
        .await
        .map_err(|e| e.to_string())?;
    Ok(matches!(done, RelayDone::DiscordReview(true)))
}

fn unchanged(language: Language) -> String {
    match language {
        Language::English => {
            "Review routing not changed: use a new owner message in this Discord room."
        }
        Language::Korean => {
            "리뷰 담당을 변경하지 않았습니다. 해당 Discord 대화에서 소유자가 새로 요청해야 합니다."
        }
    }
    .into()
}

fn status(room: &str, rule: Option<&ReviewRoute>, language: Language) -> String {
    match rule {
        Some(rule) => receipt(&rule.room, rule.external, language),
        None => receipt(room, false, language),
    }
}

/// The same scoped operation for a cited owner request and a direct Discord control.
pub(crate) async fn control(
    store: &Store,
    room: &str,
    seq: i64,
    external: Option<bool>,
    language: Language,
) -> Result<String, String> {
    let Some(external) = external else {
        let place = room.to_owned();
        let route = store
            .read(move |r| r.discord_review(&place, None))
            .await
            .map_err(|e| e.to_string())?;
        return Ok(status(room, route.as_ref(), language));
    };
    if set(store, room, seq, external).await? {
        Ok(receipt(room, external, language))
    } else {
        Err(unchanged(language))
    }
}

/// Only a standalone owner command can inspect or change the assignment directly.
pub(super) fn command(inbound: &Inbound) -> Option<&str> {
    if !inbound.authenticated_owner || inbound.edited || !inbound.plain {
        return None;
    }
    let text = inbound.text.trim();
    let (name, arg) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    (name == "!review").then(|| arg.trim())
}

/// Only new Discord messages reach here. Existing hand-offs and answers to open questions
/// keep their destinations. A bound work thread always has its own routing, even under a
/// channel reserved for external review.
pub(super) async fn route(
    store: &Store,
    inbound: &Inbound,
    stop: bool,
    language: Language,
    bot_thread: bool,
) -> Result<Route, String> {
    let command = command(inbound);
    let room = inbound.room.clone();
    let parent = inbound.parent.clone();
    let direct = command.is_some();
    let (rule, owned) = store
        .read(move |r| {
            let rule = r.discord_review(&room, parent.as_deref())?;
            let owned = bot_thread
                || (direct || rule.is_some())
                    && !r
                        .open_keys_in_thread(&format!("discord:{room}"))?
                        .is_empty();
            Ok((rule, owned))
        })
        .await
        .map_err(|e| e.to_string())?;
    if let Some(arg) = command {
        if owned {
            return Ok(Route::Receipt(
                match language {
                    Language::English => {
                        "This thread belongs to a work session. Its routing has not changed."
                    }
                    Language::Korean => {
                        "작업 세션에 연결된 스레드입니다. 담당을 변경하지 않았습니다."
                    }
                }
                .into(),
            ));
        }
        let external = match arg {
            "external" => true,
            "cataly" => false,
            "status" => {
                return Ok(Route::Receipt(status(
                    &inbound.room,
                    rule.as_ref(),
                    language,
                )));
            }
            _ => {
                return Ok(Route::Receipt(
                    "`!review external` · `!review cataly` · `!review status`".into(),
                ));
            }
        };
        return Ok(Route::Receipt(
            if set(store, &inbound.room, inbound.seq, external).await? {
                receipt(&inbound.room, external, language)
            } else {
                unchanged(language)
            },
        ));
    }
    let Some(rule) = rule.filter(|_| !owned) else {
        return Ok(Route::Normal);
    };
    if !rule.external {
        // An older review arriving via catch-up is not a new request after reassignment.
        return Ok(if inbound.seq <= rule.seq {
            Route::External
        } else {
            Route::Normal
        });
    }
    if stop {
        let room = &inbound.room;
        return Ok(Route::Receipt(match language {
            Language::English => format!(
                "No turn was interrupted. Cataly does not take reviews in <#{room}>. Other sessions are unchanged; an external publisher can still post under the same bot name."
            ),
            Language::Korean => format!(
                "중단한 턴이 없습니다. 카탈리는 <#{room}>의 리뷰를 맡지 않습니다. 다른 세션은 그대로이며 외부 게시자는 같은 봇 이름으로 계속 게시할 수 있습니다."
            ),
        }));
    }
    // A screenshot can accompany an address. Only the owner's own words count, never
    // the attachment, quoted context or a forward.
    if inbound.authenticated_owner
        && !inbound.edited
        && inbound.control_text().is_some_and(addressed)
    {
        return Ok(Route::Addressed(format!(
            "\n[review] External review reserved by Discord room {}. This address is not a transfer. Do not implement, dispatch, copy or resume work. Only explicit reassignment via review.release changes this. State the scope of any stop; independent publishers may still post under this bot name.",
            rule.room
        )));
    }
    Ok(Route::External)
}
