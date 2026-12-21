//! A run of Cataly's chat cut off by the provider's content filter offers the owner a fresh
//! conversation on a card (`src/relay/discord/questions/restart.rs`); its button closes the
//! filtered conversation, starts a new one and hands it the requests left unanswered, whose
//! answers are posted as replies to the owner's messages.

use super::*;

/// The lead's session ID and file as `chat status` reports them.
fn lead_session(hub: &TestHub) -> (String, PathBuf) {
    let lead = hub.json(&["chat", "status", "--json"]);
    (
        lead["session"]["session_id"].as_str().unwrap().to_string(),
        PathBuf::from(lead["session"]["session_file"].as_str().unwrap()),
    )
}

/// The card offering the fresh restart.
fn offer(fake: &FakeDiscord) -> Value {
    fake.wait(WAIT, |f| {
        f.bot_messages(CH).into_iter().find(|m| {
            m["content"]
                .as_str()
                .is_some_and(|c| c.contains("finish\\_reason"))
                && m["components"].as_array().is_some_and(|c| !c.is_empty())
        })
    })
}

/// A filtered run offers the restart once; another owner's press is refused; the owner's press
/// starts a new conversation that gets the cut-off request again and answers it as the reply to
/// the original message, and the card closes saying so. The old conversation's file is kept.
#[test]
fn a_filtered_chat_restarts_fresh_and_answers_the_cut_off_request() {
    let fake = FakeDiscord::start();
    let mut hub = relay_hub(&fake, &[], "");
    hub.fixture("omp", "fail", Some("FILTERED"));
    hub.start();
    ready(&hub);
    let (old_id, old_file) = lead_session(&hub);
    let source = "800000000000000091";
    fake.say(FakeDiscord::message(
        CH,
        800_000_000_000_000_091,
        OWNER,
        "please look at FILTERED",
    ));
    let card = offer(&fake);
    let card_id = card["id"].as_str().unwrap().to_string();
    let event = hub.until(WAIT, || {
        hub.events()
            .into_iter()
            .find(|e| e["kind"] == "session.filtered")
    });
    assert!(
        event["text"]
            .as_str()
            .unwrap()
            .contains("Provider finish_reason: content_filter"),
        "{event}"
    );
    assert!(
        !fake
            .creates()
            .iter()
            .any(|c| reference(c).as_deref() == Some(source)),
        "nothing answered the filtered request"
    );
    // A round later the offer is still the one card.
    std::thread::sleep(Duration::from_secs(2));
    let offers = fake
        .bot_messages(CH)
        .into_iter()
        .filter(|m| {
            m["content"]
                .as_str()
                .is_some_and(|c| c.contains("finish\\_reason"))
        })
        .count();
    assert_eq!(offers, 1);

    fake.press(OTHER, CH, &card_id, &button(&card, 0));
    let refusal = fake.wait(WAIT, |f| f.calls("POST", "/callback").into_iter().next());
    assert_eq!(refusal.body["type"], 4, "only the owner restarts Cataly");
    assert_eq!(lead_session(&hub).0, old_id);

    // The provider takes the request in the new conversation.
    hub.fixture("omp", "fail", None);
    fake.press(OWNER, CH, &card_id, &button(&card, 0));
    let answer = fake.wait(WAIT, |f| {
        f.creates()
            .into_iter()
            .find(|c| reference(c).as_deref() == Some(source))
    });
    assert_eq!(answer.body["content"], "ok");
    let (new_id, new_file) = lead_session(&hub);
    assert_ne!(new_id, old_id, "a fresh conversation, not a resume");
    let fresh = std::fs::read_to_string(&new_file).unwrap();
    assert!(fresh.contains("[fresh restart]"), "{fresh}");
    let asked = requests_in(&new_file);
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].contains("> please look at FILTERED"), "{asked:?}");
    assert!(old_file.exists(), "the old conversation is kept");
    let closed = fake.wait(WAIT, |f| {
        f.bot_messages(CH)
            .into_iter()
            .find(|m| m["id"] == card_id.as_str() && m["components"] == json!([]))
    });
    assert!(
        closed["content"]
            .as_str()
            .unwrap()
            .ends_with("답하지 못한 주인님 메시지 1개를 새 대화에 다시 넘겼습니다."),
        "{closed}"
    );
    // The answered offer is not made again.
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        fake.bot_messages(CH)
            .iter()
            .all(|m| m["id"] == card_id.as_str()
                || !m["content"]
                    .as_str()
                    .is_some_and(|c| c.contains("finish\\_reason"))),
        "one card"
    );
    assert!(hub.stop().success());
}

/// Without Gateway buttons the offer names the commands, and an explicit fresh start takes it the
/// same way: the cut-off request is answered by the new conversation as its reply.
#[test]
fn without_buttons_a_fresh_chat_start_takes_the_offer() {
    let fake = FakeDiscord::start();
    fake.set_interactions_url("https://example.invalid/interactions");
    let mut hub = relay_hub(&fake, &[], "");
    hub.fixture("omp", "fail", Some("FILTERED"));
    hub.start();
    ready(&hub);
    let (old_id, _) = lead_session(&hub);
    let source = "800000000000000092";
    fake.say(FakeDiscord::message(
        CH,
        800_000_000_000_000_092,
        OWNER,
        "again FILTERED",
    ));
    let card = fake.wait(WAIT, |f| {
        f.bot_messages(CH).into_iter().find(|m| {
            m["content"]
                .as_str()
                .is_some_and(|c| c.contains("finish\\_reason"))
        })
    });
    let text = card["content"].as_str().unwrap();
    assert!(text.contains("`cataly chat start --fresh`"), "{text}");
    assert!(
        card["components"].as_array().is_none_or(Vec::is_empty),
        "{card}"
    );
    hub.fixture("omp", "fail", None);
    let stop = hub.cli(&["chat", "stop", "--force"]);
    assert!(stop.status.success(), "{stop:?}");
    let start = hub.cli(&["chat", "start", "--fresh"]);
    assert!(start.status.success(), "{start:?}");
    let answer = fake.wait(WAIT, |f| {
        f.creates()
            .into_iter()
            .find(|c| reference(c).as_deref() == Some(source))
    });
    assert_eq!(answer.body["content"], "ok");
    assert_ne!(lead_session(&hub).0, old_id);
    assert!(hub.stop().success());
}
