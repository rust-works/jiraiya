//! Sending the queue against a Confluence that keeps what it is sent, and can
//! carry a write out and lose its answer.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

use super::*;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_queue::tests::{context, doc, hold, page, text_fact};
use crate::atlassian::confluence_queue::{enqueue, set_local_only, Origin, Request as Queue};
use crate::atlassian::confluence_types::ConfluenceContentType;

/// What a write meets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// Carried out, and the answer lost behind a gateway.
    AnswerLost,
    /// Not carried out, and the answer the same.
    RequestLost,
    /// Refused.
    Refused(u16),
    /// Turned away with a `Retry-After`.
    Busy(u16),
}

#[derive(Debug, Clone)]
struct Held {
    inline: bool,
    parent: Option<String>,
    author: String,
    version: u32,
    status: Option<String>,
    body: Value,
    selection: Option<String>,
}

#[derive(Debug, Default)]
struct Site {
    /// Which read of a footer comment, counted from 0, fails.
    fail_read: Option<usize>,
    comments: BTreeMap<String, Held>,
    page: Value,
    next: u32,
    faults: VecDeque<Fault>,
    writes: Vec<(String, String, Value)>,
}

#[derive(Clone)]
struct Fake(Arc<Mutex<Site>>);

/// Puts the mark of inline comment `id` on occurrence `nth` of `quote`, which
/// lies within one text node.
fn mark(page: &mut Value, id: &str, quote: &str, mut nth: usize) {
    for block in page["content"].as_array_mut().unwrap() {
        let nodes = block["content"].as_array_mut().unwrap();
        for at in 0..nodes.len() {
            let text = nodes[at]["text"].as_str().unwrap().to_string();
            let found: Vec<usize> = text.match_indices(quote).map(|(i, _)| i).collect();
            let Some(&start) = found.get(nth) else {
                nth -= found.len();
                continue;
            };
            let mut marks = nodes[at]["marks"].as_array().cloned().unwrap_or_default();
            let plain = marks.clone();
            marks.push(json!({"type": "annotation",
                "attrs": {"annotationType": "inlineComment", "id": format!("m{id}")}}));
            let end = start + quote.len();
            let split: Vec<Value> = [
                (&text[..start], &plain),
                (&text[start..end], &marks),
                (&text[end..], &plain),
            ]
            .into_iter()
            .filter(|(text, _)| !text.is_empty())
            .map(|(text, marks)| json!({"type": "text", "text": text, "marks": marks}))
            .collect();
            nodes.splice(at..=at, split);
            return;
        }
    }
}

impl Fake {
    fn json(&self, id: &str, held: &Held) -> Value {
        json!({
            "id": id,
            "parentCommentId": held.parent,
            "pageId": "100",
            "resolutionStatus": held.status,
            "version": {"number": held.version, "createdAt": "2026-01-02T00:00:00Z",
                        "authorId": held.author},
            "body": {"atlas_doc_format": {"value": held.body.to_string()}},
            "properties": {"inlineMarkerRef": held.inline.then(|| format!("m{id}")),
                           "inlineOriginalSelection": held.selection},
        })
    }

    fn list(&self, site: &Site, wanted: impl Fn(&Held) -> bool) -> ResponseTemplate {
        let results: Vec<Value> = site
            .comments
            .iter()
            .filter(|(_, held)| wanted(held))
            .map(|(id, held)| self.json(id, held))
            .collect();
        ResponseTemplate::new(200).set_body_json(json!({ "results": results }))
    }

    fn get(&self, site: &Site, path: &[&str]) -> ResponseTemplate {
        let ok = |body: Value| ResponseTemplate::new(200).set_body_json(body);
        match path {
            ["wiki", "rest", "api", "user", "current"] => {
                ok(json!({"accountId": "me", "displayName": "Me", "type": "known"}))
            }
            ["wiki", "api", "v2", "pages", "100"] => ok(json!({
                "id": "100", "title": "T", "status": "current", "spaceId": "1",
                "version": {"number": 2},
                "body": {"atlas_doc_format": {"value": site.page.to_string()}},
            })),
            ["wiki", "api", "v2", "spaces", "1"] => ok(json!({"id": "1", "key": "S"})),
            ["wiki", "api", "v2", "pages", "100", kind] => {
                let inline = *kind == "inline-comments";
                self.list(site, |held| held.inline == inline && held.parent.is_none())
            }
            ["wiki", "api", "v2", _, id, "children"] => {
                self.list(site, |held| held.parent.as_deref() == Some(*id))
            }
            ["wiki", "api", "v2", _, id, "versions", "1"] => match site.comments.get(*id) {
                Some(held) => ok(json!({"number": 1, "createdAt": "2026-01-01T00:00:00Z",
                              "authorId": held.author})),
                None => ResponseTemplate::new(404),
            },
            ["wiki", "api", "v2", _, id] => match site.comments.get(*id) {
                Some(held) => ok(self.json(id, held)),
                None => ResponseTemplate::new(404),
            },
            _ => ResponseTemplate::new(404),
        }
    }

    fn write(method: &str, site: &mut Site, path: &[&str], body: &Value) -> ResponseTemplate {
        let adf = |body: &Value| -> Value {
            serde_json::from_str(body["body"]["value"].as_str().unwrap()).unwrap()
        };
        match (method, path) {
            ("POST", ["wiki", "api", "v2", kind]) => {
                site.next += 1;
                let id = format!("{}", 900 + site.next);
                let inline = *kind == "inline-comments";
                let parent = body["parentCommentId"].as_str().map(str::to_string);
                let selection = body["inlineCommentProperties"]["textSelection"]
                    .as_str()
                    .map(str::to_string);
                if let Some(quote) = &selection {
                    let nth = &body["inlineCommentProperties"]["textSelectionMatchIndex"];
                    let nth = usize::try_from(nth.as_u64().unwrap()).unwrap();
                    mark(&mut site.page, &id, quote, nth);
                }
                site.comments.insert(
                    id.clone(),
                    Held {
                        inline,
                        status: (inline && parent.is_none()).then(|| "open".to_string()),
                        parent,
                        author: "me".into(),
                        version: 1,
                        body: adf(body),
                        selection,
                    },
                );
                ResponseTemplate::new(200).set_body_json(json!({ "id": id }))
            }
            ("PUT", ["wiki", "api", "v2", _, id]) => {
                let Some(held) = site.comments.get_mut(*id) else {
                    return ResponseTemplate::new(404);
                };
                if body["version"]["number"] != json!(held.version + 1) {
                    return ResponseTemplate::new(409).set_body_string("version conflict");
                }
                if let Some(resolved) = body["resolved"].as_bool() {
                    held.status = Some(if resolved { "resolved" } else { "reopened" }.into());
                } else {
                    held.version += 1;
                    held.body = adf(body);
                }
                ResponseTemplate::new(200).set_body_json(json!({}))
            }
            ("DELETE", ["wiki", "api", "v2", _, id]) => {
                if site.comments.remove(*id).is_some() {
                    ResponseTemplate::new(204)
                } else {
                    ResponseTemplate::new(404)
                }
            }
            _ => ResponseTemplate::new(404),
        }
    }
}

impl Respond for Fake {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut site = self.0.lock().unwrap();
        let path: Vec<&str> = request.url.path().trim_matches('/').split('/').collect();
        let method = request.method.as_str();
        if method == "GET" {
            if path.len() == 5 && path[3] == "footer-comments" {
                if let Some(n) = site.fail_read {
                    site.fail_read = n.checked_sub(1);
                    if n == 0 {
                        return ResponseTemplate::new(500);
                    }
                }
            }
            return self.get(&site, &path);
        }
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        site.writes.push((
            method.to_string(),
            request.url.path().to_string(),
            body.clone(),
        ));
        match site.faults.pop_front() {
            None => Self::write(method, &mut site, &path, &body),
            Some(Fault::AnswerLost) => {
                Self::write(method, &mut site, &path, &body);
                ResponseTemplate::new(502)
            }
            Some(Fault::RequestLost) => ResponseTemplate::new(502),
            Some(Fault::Refused(status)) => ResponseTemplate::new(status),
            Some(Fault::Busy(status)) => {
                ResponseTemplate::new(status).append_header("Retry-After", "0")
            }
        }
    }
}

/// A site, a store synced with it, and who sends.
struct World {
    _server: MockServer,
    _dir: tempfile::TempDir,
    fake: Fake,
    api: ConfluenceApi,
    store: PageStore,
}

impl World {
    async fn new() -> Self {
        let server = MockServer::start().await;
        let fake = Fake(Arc::new(Mutex::new(Site {
            page: doc(&[
                "Alpha beta gamma delta epsilon zeta.",
                "Another line of the page.",
            ]),
            ..Site::default()
        })));
        Mock::given(wiremock::matchers::any())
            .respond_with(fake.clone())
            .mount(&server)
            .await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "me@x.org", "tok").unwrap());
        let (dir, store) = page();
        let text = fake.0.lock().unwrap().page.clone();
        text_fact(&store, 2, text);
        Self {
            _server: server,
            _dir: dir,
            fake,
            api,
            store,
        }
    }

    /// Comment `id` of mine, both on the site and in the store.
    fn existing(&self, id: &str, inline: bool, parent: Option<&str>, body: &str) {
        self.on_site(id, inline, parent, "me", body);
        let kind = if inline {
            CommentKind::Inline
        } else {
            CommentKind::Footer
        };
        hold(&self.store, id, kind, parent, body);
    }

    fn on_site(&self, id: &str, inline: bool, parent: Option<&str>, author: &str, body: &str) {
        self.fake.0.lock().unwrap().comments.insert(
            id.into(),
            Held {
                inline,
                parent: parent.map(Into::into),
                author: author.into(),
                version: 1,
                status: (inline && parent.is_none()).then(|| "open".to_string()),
                body: doc(&[body]),
                selection: inline.then(|| "beta".to_string()),
            },
        );
    }

    fn site(&self) -> std::sync::MutexGuard<'_, Site> {
        self.fake.0.lock().unwrap()
    }

    fn fault(&self, fault: Fault) {
        self.site().faults.push_back(fault);
    }

    fn queue(&self, request: Queue) -> String {
        enqueue(&self.store, &context(), request, jiff::Timestamp::now())
            .unwrap()
            .id
    }

    fn add(&self, body: &str) -> String {
        self.queue(Queue::Comment {
            body_adf: doc(&[body]),
        })
    }

    fn reply(&self, to: &str, body: &str) -> String {
        self.queue(Queue::Reply {
            to: to.into(),
            body_adf: doc(&[body]),
        })
    }

    fn edit(&self, id: &str, body: &str) -> String {
        self.queue(Queue::Edit {
            comment_id: id.into(),
            body_adf: doc(&[body]),
        })
    }

    fn inline(&self, selection: &str) -> String {
        self.queue(Queue::InlineComment {
            body_adf: doc(&["about it"]),
            selection: selection.into(),
            match_index: None,
            file: None,
        })
    }

    fn resolve(&self, id: &str) -> String {
        self.queue(Queue::Resolve {
            comment_id: id.into(),
            resolved: true,
        })
    }

    fn delete(&self, id: &str) -> String {
        self.queue(Queue::Delete {
            comment_id: id.into(),
            orphan_replies: false,
        })
    }

    fn who() -> Sender {
        Sender {
            login: Some("basic:me@x.org".into()),
            account_id: "me".into(),
        }
    }

    async fn plan(&self) -> Vec<Outcome> {
        plan(&self.api, &self.store, &Self::who()).await.unwrap()
    }

    /// Plans, and carries the plan out.
    async fn send(&self) -> Vec<Outcome> {
        let agreed = self.plan().await;
        self.carry_out(&agreed).await
    }

    async fn carry_out(&self, agreed: &[Outcome]) -> Vec<Outcome> {
        send(
            &self.api,
            &self.store,
            &Self::who(),
            agreed,
            jiff::Timestamp::now(),
        )
        .await
        .unwrap()
    }

    fn queued(&self) -> usize {
        self.store.queue().unwrap().items.len()
    }

    fn writes(&self) -> usize {
        self.site().writes.len()
    }
}

fn verdicts(outcomes: &[Outcome]) -> Vec<Verdict> {
    outcomes.iter().map(|o| o.result).collect()
}

fn reason(outcome: &Outcome) -> &str {
    outcome.reason.as_deref().unwrap_or_default()
}

#[tokio::test]
async fn each_kind_of_change_is_planned_without_writing_and_then_sent() {
    let world = World::new().await;
    world.existing("1", true, None, "root");
    world.existing("2", false, None, "foot");
    world.existing("3", false, None, "old");
    world.existing("4", false, None, "bye");
    world.add("new");
    world.inline("gamma delta");
    world.reply("2", "answer");
    world.edit("3", "new text");
    world.resolve("1");
    world.delete("4");

    let planned = world.plan().await;
    assert_eq!(verdicts(&planned), [Verdict::WouldSend; 6]);
    assert_eq!(world.writes(), 0);
    assert_eq!(world.queued(), 6);

    let sent = world.carry_out(&planned).await;
    assert_eq!(verdicts(&sent), [Verdict::Sent; 6], "{sent:?}");
    assert_eq!(world.queued(), 0);
    let site = world.site();
    assert_eq!(site.writes.len(), 6);
    assert_eq!(site.comments["1"].status.as_deref(), Some("resolved"));
    assert_eq!(site.comments["3"].body, doc(&["new text"]));
    assert!(!site.comments.contains_key("4"));
    let inline = site
        .writes
        .iter()
        .find(|(_, path, _)| path.ends_with("inline-comments"))
        .unwrap();
    assert_eq!(
        inline.2["inlineCommentProperties"],
        json!({"textSelection": "gamma delta", "textSelectionMatchCount": 1,
               "textSelectionMatchIndex": 0})
    );
}

#[tokio::test]
async fn a_create_whose_answer_is_lost_is_found_and_not_made_twice() {
    for kind in ["footer", "inline", "reply"] {
        let world = World::new().await;
        world.existing("1", false, None, "root");
        match kind {
            "footer" => world.add("new"),
            "inline" => world.inline("gamma"),
            _ => world.reply("1", "new"),
        };
        world.fault(Fault::AnswerLost);
        let first = world.send().await;
        assert_eq!(verdicts(&first), [Verdict::Unknown], "{kind}: {first:?}");
        assert_eq!(world.queued(), 1);

        let second = world.send().await;
        assert_eq!(
            verdicts(&second),
            [Verdict::Completed],
            "{kind}: {second:?}"
        );
        assert_eq!(second[0].comment_id.as_deref(), Some("901"));
        assert_eq!(world.writes(), 1, "{kind}");
        assert_eq!(world.queued(), 0);
    }
}

#[tokio::test]
async fn a_create_whose_request_is_lost_is_sent_again() {
    let world = World::new().await;
    world.add("new");
    world.fault(Fault::RequestLost);
    assert_eq!(verdicts(&world.send().await), [Verdict::Unknown]);
    assert_eq!(verdicts(&world.send().await), [Verdict::Sent]);
    assert_eq!(world.site().comments.len(), 1);
}

#[tokio::test]
async fn a_comment_that_was_already_there_is_not_taken_for_the_one_sent() {
    let world = World::new().await;
    // The same words, made before the change was queued, but not yet synced.
    world.on_site("5", false, None, "me", "new");
    // And someone else's, made while the answer was lost.
    world.add("new");
    world.fault(Fault::RequestLost);
    world.send().await;
    world.on_site("6", false, None, "them", "new");
    assert_eq!(verdicts(&world.send().await), [Verdict::Sent]);
    assert_eq!(world.writes(), 2);
}

#[tokio::test]
async fn an_unclear_create_is_held_and_can_be_posted_as_new() {
    let world = World::new().await;
    let id = world.add("new");
    world.fault(Fault::AnswerLost);
    world.send().await;
    // What was stored does not read as what was sent.
    world.site().comments.get_mut("901").unwrap().body = doc(&["New."]);
    let held = world.send().await;
    assert_eq!(verdicts(&held), [Verdict::Held]);
    assert!(reason(&held[0]).contains("901"), "{held:?}");
    assert_eq!(world.writes(), 1);

    crate::atlassian::confluence_queue::post_as_new(&world.store, &id, None).unwrap();
    // The store holds nothing of the first, so it is listed before the send.
    assert_eq!(verdicts(&world.send().await), [Verdict::Sent]);
    assert_eq!(world.writes(), 2);
}

#[tokio::test]
async fn a_second_change_alike_is_not_taken_to_be_the_first() {
    let world = World::new().await;
    world.add("+1");
    world.add("+1");
    world.fault(Fault::RequestLost);
    let first = world.send().await;
    // Nothing more is sent after an unknown outcome.
    assert_eq!(verdicts(&first), [Verdict::Unknown, Verdict::Held]);
    assert_eq!(world.writes(), 1);
    assert_eq!(verdicts(&world.send().await), [Verdict::Sent; 2]);
    assert_eq!(world.site().comments.len(), 2);
}

#[tokio::test]
async fn the_http_client_does_not_repeat_a_create() {
    for (status, expected) in [(503, Verdict::Failed), (502, Verdict::Unknown)] {
        let world = World::new().await;
        world.add("new");
        world.fault(Fault::Busy(status));
        let outcome = world.send().await;
        assert_eq!(world.writes(), 1, "{status}");
        assert!(
            matches!(outcome[0].result, Verdict::Failed | Verdict::Unknown),
            "{expected:?}: {outcome:?}"
        );
        assert_eq!(world.queued(), 1);
    }
    // A 429 was not carried out, so it is repeated, and makes one comment.
    let world = World::new().await;
    world.add("new");
    world.fault(Fault::Busy(429));
    assert_eq!(verdicts(&world.send().await), [Verdict::Sent]);
    assert_eq!(world.writes(), 2);
    assert_eq!(world.site().comments.len(), 1);
}

#[tokio::test]
async fn a_refusal_keeps_the_change_with_the_reason_and_sends_the_rest() {
    let world = World::new().await;
    world.add("one");
    world.add("two");
    world.fault(Fault::Refused(400));
    let outcomes = world.send().await;
    assert_eq!(verdicts(&outcomes), [Verdict::Failed, Verdict::Sent]);
    let kept = world.store.queue().unwrap().items.remove(0);
    assert!(kept.attempt.is_none() && kept.held.is_some(), "{kept:?}");
}

#[tokio::test]
async fn an_edit_of_a_comment_edited_too_is_held_with_both() {
    let world = World::new().await;
    world.existing("3", false, None, "old");
    world.edit("3", "mine");
    {
        let mut site = world.site();
        let held = site.comments.get_mut("3").unwrap();
        held.version = 2;
        held.body = doc(&["theirs"]);
    }
    let outcomes = world.send().await;
    assert_eq!(verdicts(&outcomes), [Verdict::Held]);
    assert_eq!(outcomes[0].body.as_deref(), Some("mine"));
    assert_eq!(outcomes[0].body_on_confluence.as_deref(), Some("theirs"));
    assert_eq!(world.writes(), 0);
}

#[tokio::test]
async fn an_edit_already_made_is_done_and_an_edit_whose_answer_is_lost_is_found() {
    let world = World::new().await;
    world.existing("3", false, None, "old");
    world.edit("3", "mine");
    world.fault(Fault::AnswerLost);
    assert_eq!(verdicts(&world.send().await), [Verdict::Unknown]);
    let again = world.send().await;
    assert_eq!(verdicts(&again), [Verdict::Completed], "{again:?}");
    assert_eq!(world.writes(), 1);
    assert_eq!(world.site().comments["3"].version, 2);
}

#[tokio::test]
async fn an_edit_is_sent_with_the_version_it_expects() {
    let world = World::new().await;
    world.existing("3", false, None, "old");
    world.edit("3", "mine");
    // Resolving can move the version without changing the words.
    world.site().comments.get_mut("3").unwrap().version = 4;
    assert_eq!(verdicts(&world.send().await), [Verdict::Sent]);
    assert_eq!(world.site().writes[0].2["version"]["number"], 5);
}

#[tokio::test]
async fn a_reply_to_a_resolved_thread_is_sent_and_said() {
    let world = World::new().await;
    world.existing("1", true, None, "root");
    world.reply("1", "answer");
    world.site().comments.get_mut("1").unwrap().status = Some("resolved".into());
    let outcomes = world.send().await;
    assert_eq!(verdicts(&outcomes), [Verdict::Sent]);
    assert!(
        reason(&outcomes[0]).contains("stays resolved"),
        "{outcomes:?}"
    );
    assert_eq!(
        world.site().comments["1"].status.as_deref(),
        Some("resolved")
    );
}

#[tokio::test]
async fn a_reply_or_edit_of_a_comment_that_is_gone_is_held() {
    let world = World::new().await;
    world.existing("1", false, None, "root");
    world.existing("3", false, None, "old");
    world.reply("1", "answer");
    world.edit("3", "mine");
    world.site().comments.clear();
    let outcomes = world.send().await;
    assert_eq!(verdicts(&outcomes), [Verdict::Held; 2]);
    assert!(reason(&outcomes[0]).contains("post-as-new"), "{outcomes:?}");
    assert_eq!(world.writes(), 0);
    assert_eq!(world.queued(), 2);
}

#[tokio::test]
async fn resolving_what_is_resolved_is_nothing_to_do() {
    let world = World::new().await;
    world.existing("1", true, None, "root");
    world.resolve("1");
    world.site().comments.get_mut("1").unwrap().status = Some("resolved".into());
    let outcomes = world.send().await;
    assert_eq!(verdicts(&outcomes), [Verdict::Completed]);
    assert_eq!(world.writes(), 0);
    assert_eq!(world.queued(), 0);
}

/// What can happen to a thread between queuing and sending.
#[tokio::test]
async fn a_resolve_or_delete_of_a_thread_that_changed_is_held() {
    type Change = fn(&World);
    let changes: [(Change, &str); 4] = [
        (
            |w| w.on_site("7", true, Some("1"), "them", "new"),
            "reply 7 is new",
        ),
        (
            |w| w.site().comments.get_mut("2").unwrap().body = doc(&["edited"]),
            "reply 2 was edited",
        ),
        (
            |w| w.site().comments.get_mut("1").unwrap().body = doc(&["edited"]),
            "comment 1 was edited",
        ),
        (
            |w| w.site().comments.get_mut("1").unwrap().status = Some("dangling".into()),
            "",
        ),
    ];
    for (change, why) in changes {
        for delete in [false, true] {
            if delete && why.is_empty() {
                continue;
            }
            let world = World::new().await;
            world.existing("1", true, None, "root");
            world.existing("2", true, Some("1"), "answer");
            if delete {
                world.queue(Queue::Delete {
                    comment_id: "1".into(),
                    orphan_replies: true,
                });
            } else {
                world.resolve("1");
            }
            change(&world);
            let outcomes = world.send().await;
            assert_eq!(verdicts(&outcomes), [Verdict::Held], "{why}");
            assert!(reason(&outcomes[0]).contains(why), "{why}: {outcomes:?}");
            assert_eq!(world.writes(), 0);
        }
    }
}

#[tokio::test]
async fn a_change_is_judged_again_just_before_it_is_sent() {
    let world = World::new().await;
    world.existing("1", true, None, "root");
    world.resolve("1");
    let planned = world.plan().await;
    world.on_site("7", true, Some("1"), "them", "wait");
    assert_eq!(verdicts(&world.carry_out(&planned).await), [Verdict::Held]);
    assert_eq!(world.writes(), 0);
}

#[tokio::test]
async fn ones_own_changes_do_not_hold_the_ones_after_them() {
    let world = World::new().await;
    world.existing("1", true, None, "root");
    world.edit("1", "better");
    world.reply("1", "answer");
    world.resolve("1");
    let outcomes = world.send().await;
    assert_eq!(verdicts(&outcomes), [Verdict::Sent; 3], "{outcomes:?}");
}

#[tokio::test]
async fn a_delete_that_gained_ones_own_reply_is_held_without_orphaning() {
    let world = World::new().await;
    world.existing("1", false, None, "root");
    world.reply("1", "answer");
    world.delete("1");
    let outcomes = world.send().await;
    assert_eq!(verdicts(&outcomes), [Verdict::Sent, Verdict::Held]);
    assert!(world.site().comments.contains_key("1"));
}

#[tokio::test]
async fn an_inline_comment_follows_text_that_moved_and_is_held_on_text_that_changed() {
    for (text, sent) in [
        (
            vec![
                "New first line.",
                "Alpha beta gamma delta epsilon zeta.",
                "Another line of the page.",
            ],
            true,
        ),
        (
            vec![
                "Alpha beta rewritten delta epsilon zeta.",
                "Another line of the page.",
            ],
            false,
        ),
        (vec!["Nothing of the sort."], false),
    ] {
        let world = World::new().await;
        world.inline("gamma");
        world.site().page = doc(&text);
        let outcomes = world.send().await;
        let expected = if sent { Verdict::Sent } else { Verdict::Held };
        assert_eq!(verdicts(&outcomes), [expected], "{text:?}: {outcomes:?}");
        assert_eq!(world.writes(), usize::from(sent));
    }
}

#[tokio::test]
async fn a_comment_on_text_not_yet_pushed_waits_for_it() {
    let world = World::new().await;
    let local = doc(&[
        "Alpha beta gamma delta epsilon zeta.",
        "A line only in the file.",
    ]);
    world.queue(Queue::InlineComment {
        body_adf: doc(&["soon"]),
        selection: "only in the file".into(),
        match_index: None,
        file: Some(Box::new(serde_json::from_value(local.clone()).unwrap())),
    });
    let outcomes = world.send().await;
    assert_eq!(verdicts(&outcomes), [Verdict::Held]);
    assert!(reason(&outcomes[0]).contains("push"), "{outcomes:?}");
    world.site().page = local;
    assert_eq!(verdicts(&world.send().await), [Verdict::Sent]);
}

#[tokio::test]
async fn local_only_and_other_authors_changes_are_not_sent() {
    let world = World::new().await;
    let id = world.add("private");
    set_local_only(&world.store, &id, true).unwrap();
    let mut theirs = context();
    theirs.author.login = Some("basic:them@x.org".into());
    enqueue(
        &world.store,
        &theirs,
        Queue::Comment {
            body_adf: doc(&["theirs"]),
        },
        jiff::Timestamp::now(),
    )
    .unwrap();
    let mut other = context();
    other.author.account_id = Some("someone".into());
    enqueue(
        &world.store,
        &other,
        Queue::Comment {
            body_adf: doc(&["other account"]),
        },
        jiff::Timestamp::now(),
    )
    .unwrap();
    let outcomes = world.send().await;
    assert_eq!(
        verdicts(&outcomes),
        [Verdict::LocalOnly, Verdict::Held, Verdict::Held]
    );
    assert_eq!(world.writes(), 0);
    assert_eq!(world.queued(), 3);
}

#[tokio::test]
async fn two_sends_of_one_queue_send_each_change_once() {
    let world = World::new().await;
    world.add("once");
    let agreed = world.plan().await;
    let (a, b) = tokio::join!(world.carry_out(&agreed), world.carry_out(&agreed));
    let mut both = [a[0].result, b[0].result];
    both.sort_by_key(|v| *v != Verdict::Sent);
    assert_eq!(both, [Verdict::Sent, Verdict::Held]);
    assert_eq!(world.writes(), 1);
}

#[tokio::test]
async fn a_change_queued_after_the_list_was_shown_is_not_sent() {
    let world = World::new().await;
    world.add("shown");
    let agreed = world.plan().await;
    world.add("not shown");
    assert_eq!(world.carry_out(&agreed).await.len(), 1);
    assert_eq!(world.writes(), 1);
    assert_eq!(world.queued(), 1);
}

#[tokio::test]
async fn a_change_that_cannot_be_checked_does_not_keep_the_rest() {
    let world = World::new().await;
    let mut blog = context();
    blog.content_type = Some(ConfluenceContentType::BlogPost);
    let request = Queue::InlineComment {
        body_adf: doc(&["x"]),
        selection: "gamma".into(),
        match_index: None,
        file: None,
    };
    enqueue(&world.store, &blog, request, jiff::Timestamp::now()).unwrap();
    world.add("fine");
    let outcomes = world.send().await;
    assert_eq!(
        verdicts(&outcomes),
        [Verdict::Held, Verdict::Sent],
        "{outcomes:?}"
    );
}

/// An OAuth login as the CLI names it, with the account it synced as, if any.
fn oauth_author(account: Option<&str>) -> Origin {
    let mut origin = context();
    origin.author.login = Some("oauth:x".into());
    origin.author.account_id = account.map(Into::into);
    origin
}

#[tokio::test]
async fn a_login_that_names_no_person_is_not_taken_for_the_author() {
    let world = World::new().await;
    let request = Queue::Comment {
        body_adf: doc(&["B's words"]),
    };
    enqueue(
        &world.store,
        &oauth_author(None),
        request,
        jiff::Timestamp::now(),
    )
    .unwrap();
    // The same login name, another person.
    let other = Sender {
        login: Some("oauth:x".into()),
        account_id: "me".into(),
    };
    let planned = plan(&world.api, &world.store, &other).await.unwrap();
    assert_eq!(verdicts(&planned), [Verdict::Held]);
    assert!(
        reason(&planned[0]).contains("cannot be verified")
            || reason(&planned[0]).contains("author"),
        "{planned:?}"
    );
}

/// An inline comment on a page unchanged since it was selected goes where it
/// was chosen, however little the text around it says.
#[tokio::test]
async fn an_inline_comment_on_an_unchanged_page_is_sent_to_the_chosen_occurrence() {
    let fox = "The quick brown fox jumps over the lazy dog near the river bank today.";
    let cases: [(&[&str], &str, Option<usize>); 4] = [
        (&["Ship in March."], "March", None),
        (&["Some words here"], "words", None),
        (&["Status", "Done", "Owner", "Sam"], "Done", None),
        (&[fox, fox, fox, fox, fox], "lazy dog", Some(3)),
    ];
    for (text, quote, match_index) in cases {
        let world = World::new().await;
        world.site().page = doc(text);
        text_fact(&world.store, 3, doc(text));
        world.queue(Queue::InlineComment {
            body_adf: doc(&["about it"]),
            selection: quote.into(),
            match_index,
            file: None,
        });
        world.fault(Fault::AnswerLost);
        let planned = world.plan().await;
        let nth = format!("(occurrence {} of ", match_index.unwrap_or(1));
        assert!(planned[0].action.contains(&nth), "{planned:?}");
        assert_eq!(
            verdicts(&world.carry_out(&planned).await),
            [Verdict::Unknown],
            "{text:?}"
        );
        assert_eq!(
            world.site().writes[0].2["inlineCommentProperties"]["textSelectionMatchIndex"],
            match_index.map_or(0, |i| i - 1),
            "{text:?}"
        );
        // And the comment made there is known for the one sent.
        assert_eq!(
            verdicts(&world.send().await),
            [Verdict::Completed],
            "{text:?}"
        );
        assert_eq!(world.writes(), 1);
    }
}

#[tokio::test]
async fn a_comment_alike_on_another_occurrence_is_not_taken_for_the_one_sent() {
    let world = World::new().await;
    let text = doc(&[
        "Alpha beta gamma delta epsilon zeta.",
        "Second mention of gamma right here.",
    ]);
    world.site().page = text.clone();
    text_fact(&world.store, 3, text);
    world.queue(Queue::InlineComment {
        body_adf: doc(&["typo"]),
        selection: "gamma".into(),
        match_index: Some(2),
        file: None,
    });
    world.fault(Fault::RequestLost);
    world.send().await;
    // The same words from the same person, on the first one.
    world.on_site("7", true, None, "me", "typo");
    {
        let mut site = world.site();
        site.comments.get_mut("7").unwrap().selection = Some("gamma".into());
        mark(&mut site.page, "7", "gamma", 0);
    }
    let outcomes = world.send().await;
    assert_eq!(verdicts(&outcomes), [Verdict::Held], "{outcomes:?}");
    assert_eq!(world.queued(), 1);
}

#[tokio::test]
async fn a_change_that_is_not_as_it_was_shown_is_not_made() {
    let world = World::new().await;
    let id = world.add("new");
    world.fault(Fault::AnswerLost);
    world.send().await;
    // Shown as already made; before the answer, told to post it again.
    let shown = world.plan().await;
    assert_eq!(verdicts(&shown), [Verdict::WouldComplete]);
    crate::atlassian::confluence_queue::post_as_new(&world.store, &id, None).unwrap();
    let outcomes = world.carry_out(&shown).await;
    assert_eq!(verdicts(&outcomes), [Verdict::Held], "{outcomes:?}");
    assert!(
        reason(&outcomes[0]).contains("changed after"),
        "{outcomes:?}"
    );
    assert_eq!((world.writes(), world.queued()), (1, 1));
}

/// The approvals of those of `planned` that have the IDs `ids`.
fn approvals(planned: &[Outcome], ids: &[&String]) -> Vec<Approval> {
    planned
        .iter()
        .filter(|o| ids.contains(&&o.id))
        .map(|o| o.approval.as_ref().unwrap().parse().unwrap())
        .collect()
}

impl World {
    async fn send_approved(&self, approvals: &[Approval]) -> Vec<Outcome> {
        let agreed = approved(self.plan().await, approvals);
        self.carry_out(&agreed).await
    }
}

#[tokio::test]
async fn only_what_was_approved_is_sent() {
    let world = World::new().await;
    world.existing("1", true, None, "root");
    let first = world.add("first");
    let refused = world.add("not agreed to");
    let resolve = world.resolve("1");
    let shown = world.plan().await;
    let later = world.add("queued later");

    let outcomes = world
        .send_approved(&approvals(&shown, &[&first, &resolve]))
        .await;
    assert_eq!(verdicts(&outcomes), [Verdict::Sent; 2], "{outcomes:?}");
    assert!(outcomes.iter().all(|o| o.approval.is_none()));
    assert_eq!(world.writes(), 2);
    let left = world.store.queue().unwrap().items;
    let left: Vec<&String> = left.iter().map(|item| &item.id).collect();
    assert_eq!(left.len(), 2);
    assert!(left.contains(&&refused) && left.contains(&&later));

    // Approving again what was sent sends nothing.
    let outcomes = world.send_approved(&approvals(&shown, &[&first])).await;
    assert_eq!(verdicts(&outcomes), [Verdict::Held]);
    assert!(reason(&outcomes[0]).contains("no longer queued"));
    assert_eq!(world.writes(), 2);
}

#[tokio::test]
async fn approved_changes_do_not_hold_the_ones_after_them() {
    let world = World::new().await;
    world.existing("1", true, None, "root");
    let ids = [
        world.reply("1", "done"),
        world.edit("1", "new"),
        world.resolve("1"),
    ];
    let shown = world.plan().await;
    let outcomes = world
        .send_approved(&approvals(&shown, &[&ids[0], &ids[1], &ids[2]]))
        .await;
    assert_eq!(verdicts(&outcomes), [Verdict::Sent; 3], "{outcomes:?}");
}

#[tokio::test]
async fn an_approved_change_that_would_do_something_else_is_held() {
    // The text moved, so that another occurrence would be sent to.
    let world = World::new().await;
    let id = world.inline("gamma delta");
    let given = approvals(&world.plan().await, &[&id]);
    world.site().page = doc(&[
        "First gamma delta here.",
        "Alpha beta gamma delta epsilon zeta.",
        "Another line of the page.",
    ]);
    let outcomes = world.send_approved(&given).await;
    assert_eq!(verdicts(&outcomes), [Verdict::Held], "{outcomes:?}");
    assert!(reason(&outcomes[0]).contains("after it was approved"));

    // Its body was changed under the same ID.
    let world = World::new().await;
    let id = world.add("agreed words");
    let given = approvals(&world.plan().await, &[&id]);
    let mut item = world.store.queue().unwrap().items.remove(0);
    item.action = Action::Comment {
        body_adf: doc(&["other words"]),
    };
    world.store.save_queued(&item).unwrap();
    let outcomes = world.send_approved(&given).await;
    assert_eq!(verdicts(&outcomes), [Verdict::Held], "{outcomes:?}");

    // Another send of mine added to the thread that was to be deleted. The
    // queue takes that for known, but the user was not shown it.
    let world = World::new().await;
    world.existing("4", true, None, "bye");
    let resolve = world.resolve("4");
    let reply = world.reply("4", "wait");
    let shown = world.plan().await;
    let elsewhere = world.send_approved(&approvals(&shown, &[&reply])).await;
    assert_eq!(verdicts(&elsewhere), [Verdict::Sent]);
    let outcomes = world.send_approved(&approvals(&shown, &[&resolve])).await;
    assert_eq!(verdicts(&outcomes), [Verdict::Held], "{outcomes:?}");
    assert_eq!(world.writes(), 1);

    // It became a removal.
    let world = World::new().await;
    world.existing("1", true, None, "root");
    let id = world.resolve("1");
    let given = approvals(&world.plan().await, &[&id]);
    world.site().comments.get_mut("1").unwrap().status = Some("resolved".into());
    let outcomes = world.send_approved(&given).await;
    assert_eq!(verdicts(&outcomes), [Verdict::Held], "{outcomes:?}");
    // Which can be approved in turn.
    let given = approvals(&world.plan().await, &[&id]);
    let outcomes = world.send_approved(&given).await;
    assert_eq!(verdicts(&outcomes), [Verdict::Completed], "{outcomes:?}");
    assert_eq!((world.writes(), world.queued()), (0, 0));
}

#[tokio::test]
async fn a_send_with_an_unknown_outcome_is_approved_anew() {
    let world = World::new().await;
    let id = world.add("new");
    let given = approvals(&world.plan().await, &[&id]);
    world.fault(Fault::RequestLost);
    let outcomes = world.send_approved(&given).await;
    assert_eq!(verdicts(&outcomes), [Verdict::Unknown]);
    let outcomes = world.send_approved(&given).await;
    assert_eq!(verdicts(&outcomes), [Verdict::Held], "{outcomes:?}");
    let given = approvals(&world.plan().await, &[&id]);
    let outcomes = world.send_approved(&given).await;
    assert_eq!(verdicts(&outcomes), [Verdict::Sent], "{outcomes:?}");
    assert_eq!(world.queued(), 0);
}

#[tokio::test]
async fn an_approval_is_for_one_account_and_only_of_what_would_be_done() {
    let world = World::new().await;
    world.existing("3", false, None, "old");
    let id = world.add("new");
    let edit = world.edit("3", "mine");
    world.site().comments.get_mut("3").unwrap().body = doc(&["theirs"]);
    let planned = world.plan().await;
    assert_eq!(verdicts(&planned), [Verdict::WouldSend, Verdict::Held]);
    assert!(planned[1].approval.is_none());
    // The reason a change is held for is not hidden by a stale approval.
    let stale: Approval = format!("{edit}:{}", "0".repeat(64)).parse().unwrap();
    let agreed = approved(planned, &[stale]);
    assert_eq!(agreed.len(), 1);
    assert!(reason(&agreed[0]).contains("edited on Confluence too"));

    let item = world.store.queue().unwrap().items.remove(0);
    assert_eq!(item.id, id);
    let step = done("the same");
    let of = |account: &str| {
        let who = Sender {
            account_id: account.into(),
            ..World::who()
        };
        approval(&item, &step, &who).unwrap()
    };
    assert_eq!(of("me"), of("me"));
    assert_ne!(of("me"), of("you"));
}

#[test]
fn only_a_whole_approval_is_taken() {
    let digest = "a".repeat(64);
    assert!(format!("0123456789ab:{digest}").parse::<Approval>().is_ok());
    for bad in [
        "0123456789ab".to_string(),
        format!("0123456789ab:{}", &digest[1..]),
        format!("../456789abc:{digest}"),
        format!("0123456789ab:{}é", &digest[2..]),
        digest,
    ] {
        assert!(bad.parse::<Approval>().is_err(), "{bad}");
    }
}

#[tokio::test]
async fn a_delete_sent_from_here_is_recorded_as_one() {
    let world = World::new().await;
    world.existing("4", false, None, "bye");
    world.delete("4");
    let planned = world.plan().await;
    assert_eq!(planned[0].target.as_deref(), Some("bye"));
    assert_eq!(verdicts(&world.carry_out(&planned).await), [Verdict::Sent]);
    let state = world.store.read().unwrap();
    assert!(state.comments["4"].deleted_by_jiraiya() && !state.comments["4"].listed());
}

#[tokio::test]
async fn a_delete_whose_answer_is_lost_is_still_recorded_as_one() {
    let world = World::new().await;
    world.existing("4", false, None, "bye");
    world.delete("4");
    world.fault(Fault::AnswerLost);
    assert_eq!(verdicts(&world.send().await), [Verdict::Unknown]);
    assert_eq!(verdicts(&world.send().await), [Verdict::Completed]);
    assert_eq!((world.writes(), world.queued()), (1, 0));
    let state = world.store.read().unwrap();
    assert!(state.comments["4"].deleted_by_jiraiya() && !state.comments["4"].listed());
}

#[tokio::test]
async fn a_comment_someone_else_deleted_after_a_refused_delete_is_not_recorded_as_ours() {
    let world = World::new().await;
    world.existing("4", false, None, "bye");
    world.delete("4");
    world.fault(Fault::Refused(403));
    assert_eq!(verdicts(&world.send().await), [Verdict::Failed]);
    world.site().comments.remove("4");
    assert_eq!(verdicts(&world.send().await), [Verdict::Completed]);
    assert!(!world.store.read().unwrap().comments["4"].deleted_by_jiraiya());
}

#[tokio::test]
async fn a_delete_that_was_never_sent_is_not_recorded_as_ours() {
    // Each of the reads before the DELETE fails in turn.
    for fail_read in 0..8 {
        let world = World::new().await;
        world.existing("4", false, None, "bye");
        world.delete("4");
        let planned = world.plan().await;
        world.site().fail_read = Some(fail_read);
        world.carry_out(&planned).await;
        if world.writes() > 0 {
            assert!(fail_read >= 2, "too few reads were failed");
            return;
        }
        let kept = world.store.queue().unwrap().items.remove(0);
        assert!(kept.attempt.is_none(), "read {fail_read}: {kept:?}");
        // Someone else deletes it.
        world.site().fail_read = None;
        world.site().comments.remove("4");
        assert_eq!(verdicts(&world.send().await), [Verdict::Completed]);
        assert!(!world.store.read().unwrap().comments["4"].deleted_by_jiraiya());
    }
    panic!("the DELETE was never sent");
}
