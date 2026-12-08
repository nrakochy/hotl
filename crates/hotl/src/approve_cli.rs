//! `hotl approve` (0058 T9): answer a parked ask or question from a second
//! terminal, without attaching.
//!
//! A backgrounded session parks whatever it is waiting on until someone
//! attaches (`session_server.rs`). Attaching to answer one y/N takes over the
//! session and evicts whoever else was there; this connects, answers by id,
//! and leaves. It is the CLI half of `human_input`: a workflow that pauses
//! for a person is only useful if the person can answer from where they are.

use hotl_platform::Ipc as _;
use hotl_tui::client::{AcpClient, ServerMsg};
use serde_json::Value;

pub(crate) const USAGE: &str = "usage:\n  \
     hotl approve <session>                          list what it is waiting on\n  \
     hotl approve <session> --ask <id> allow|deny     answer a permission ask\n  \
     hotl approve <session> --egress <id> allow|deny  answer a network ask\n  \
     hotl approve <session> --question <id> <option>\n                                                  \
     answer an ask_user question";

const READY_LIMIT: std::time::Duration = std::time::Duration::from_secs(3);

pub(crate) async fn approve_main(args: &[String]) -> i32 {
    let Some(id) = args.first() else {
        eprintln!("{USAGE}");
        return 2;
    };
    if id.starts_with('-') {
        eprintln!("hotl approve: unknown argument `{id}`\n{USAGE}");
        return 2;
    }
    let answer = match parse(&args[1..]) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("hotl approve: {e}\n{USAGE}");
            return 2;
        }
    };
    let id = match crate::session_server::resolve_live(id) {
        Ok(full) => full,
        Err(crate::session_server::NotLive::Missing) => {
            eprintln!("hotl approve: no live session `{id}` (`hotl attach` lists them)");
            return 1;
        }
        Err(not_live) => {
            eprintln!("hotl approve: {}", not_live.message(id));
            return not_live.code();
        }
    };
    connect(&id, answer).await
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Ask { id: u64, allow: bool },
    Egress { id: u64, allow: bool },
    Question { id: u64, option: String },
}

impl Answer {
    fn id(&self) -> u64 {
        match self {
            Answer::Ask { id, .. } | Answer::Egress { id, .. } | Answer::Question { id, .. } => *id,
        }
    }

    fn answers(&self, parked: &ServerMsg) -> bool {
        match (self, parked) {
            (Answer::Ask { id, .. }, ServerMsg::PermissionRequest { req_id, .. })
            | (Answer::Egress { id, .. }, ServerMsg::EgressRequest { req_id, .. })
            | (Answer::Question { id, .. }, ServerMsg::QuestionRequest { req_id, .. }) => {
                id == req_id
            }
            _ => false,
        }
    }
}

/// What the caller asked us to send, or `None` to just list.
pub(crate) fn parse(args: &[String]) -> Result<Option<Answer>, String> {
    if let Some(extra) = args.get(3) {
        return Err(format!("unknown argument `{extra}`"));
    }
    match args.first().map(String::as_str) {
        None => Ok(None),
        Some(flag @ ("--ask" | "--egress")) => {
            let id = num(args.get(1), flag)?;
            let verdict = args
                .get(2)
                .map(String::as_str)
                .ok_or_else(|| format!("`{flag} <id>` needs `allow` or `deny`"))?;
            let allow = match verdict {
                "allow" => true,
                "deny" => false,
                other => {
                    return Err(format!("`{other}` is not `allow` or `deny`"));
                }
            };
            if flag == "--ask" {
                Ok(Some(Answer::Ask { id, allow }))
            } else {
                Ok(Some(Answer::Egress { id, allow }))
            }
        }
        Some("--question") => {
            let id = num(args.get(1), "--question")?;
            let option = args
                .get(2)
                .ok_or("`--question <id>` needs the option label to choose")?;
            Ok(Some(Answer::Question {
                id,
                option: option.clone(),
            }))
        }
        Some(other) => Err(format!("unknown argument `{other}`")),
    }
}

fn num(raw: Option<&String>, flag: &str) -> Result<u64, String> {
    raw.ok_or_else(|| format!("`{flag}` needs the id from the listing"))?
        .parse()
        .map_err(|_| format!("`{flag}` takes a number — the id from the listing"))
}

#[derive(Debug, PartialEq, Eq)]
enum Unready {
    Closed,
    Refused(String),
    TimedOut,
}

async fn until_ready<R: tokio::io::AsyncRead + Unpin>(
    lines: &mut hotl_rpc::LineReader<R>,
    limit: std::time::Duration,
) -> Result<Vec<ServerMsg>, Unready> {
    let deadline = tokio::time::Instant::now() + limit;
    let mut parked = Vec::new();
    loop {
        let msg = match tokio::time::timeout_at(deadline, crate::attach::next_message(lines)).await
        {
            Err(_) => return Err(Unready::TimedOut),
            Ok(Some(Some(msg))) => msg,
            Ok(Some(None)) => continue,
            Ok(None) => return Err(Unready::Closed),
        };
        if msg.get("method").and_then(Value::as_str) == Some(hotl_wire::ext::SIDE_READY) {
            return Ok(parked);
        }
        match hotl_tui::client::decode(&msg) {
            Some(
                msg @ (ServerMsg::PermissionRequest { .. }
                | ServerMsg::QuestionRequest { .. }
                | ServerMsg::EgressRequest { .. }),
            ) => parked.push(msg),
            Some(ServerMsg::Response { result: Err(e), .. }) => return Err(Unready::Refused(e)),
            _ => {}
        }
    }
}

async fn connect(id: &str, answer: Option<Answer>) -> i32 {
    let stream = match hotl_platform::IPC.connect(id).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("hotl approve: could not connect to `{id}`: {e} (is it still running?)");
            return 1;
        }
    };
    let (read, write) = tokio::io::split(stream);
    let token = match std::fs::read_to_string(crate::session_server::token_path(id)) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("hotl approve: no session token for `{id}` ({e}); is it still running?");
            return 1;
        }
    };
    let mut client = AcpClient::new(write);
    let mut lines = crate::attach::line_reader(read);
    let params = crate::attach::initialize_params(token.trim(), "hotl-approve", true);
    if client.request("initialize", params).is_err() {
        eprintln!("hotl approve: could not authenticate to `{id}`");
        return 1;
    }
    let parked = match until_ready(&mut lines, READY_LIMIT).await {
        Ok(parked) => parked,
        Err(Unready::Closed) => {
            eprintln!("hotl approve: could not authenticate to `{id}`");
            return 1;
        }
        Err(Unready::Refused(e)) => {
            eprintln!("hotl approve: `{id}` refused the connection: {e}");
            return 1;
        }
        Err(Unready::TimedOut) => {
            eprintln!(
                "hotl approve: {id} did not answer in 3 s — is it an older hotl? attach to it instead"
            );
            return 1;
        }
    };
    for p in &parked {
        client.note_server_msg(p);
    }

    let Some(answer) = answer else {
        if parked.is_empty() {
            println!("{id} is not waiting on anything.");
        } else {
            println!("{id} is waiting on:");
            for p in &parked {
                println!("  {}", describe(p));
            }
        }
        return 0;
    };

    let want = answer.id();
    if !parked.iter().any(|p| answer.answers(p)) {
        eprintln!(
            "hotl approve: {id} has nothing parked with id {want} of that kind. Run `hotl approve \
             {id}` to see what it is waiting on."
        );
        return 1;
    }
    let sent = match answer {
        Answer::Ask { id, allow } => client.reply_permission(id, allow, false, None),
        Answer::Egress { id, allow } => client.reply_egress(id, allow),
        Answer::Question { id, option } => client.reply_question(id, vec![option], None),
    };
    if sent.is_err() || client.flushed().await.is_err() {
        eprintln!("hotl approve: could not send the answer to `{id}`");
        return 1;
    }
    let _ = tokio::time::timeout(READY_LIMIT, async {
        while crate::attach::next_message(&mut lines).await.is_some() {}
    })
    .await;
    println!("answered {id} #{want}");
    0
}

/// One parked item as the listing shows it.
fn describe(msg: &ServerMsg) -> String {
    match msg {
        ServerMsg::PermissionRequest {
            req_id, summary, ..
        } => format!("#{req_id} ask — {summary} (--ask {req_id} allow|deny)"),
        ServerMsg::QuestionRequest { req_id, question } => {
            let options: Vec<&str> = question.options.iter().map(|o| o.label.as_str()).collect();
            let what = if question.header.is_empty() {
                question.prompt.clone()
            } else {
                format!("{}: {}", question.header, question.prompt)
            };
            format!(
                "#{req_id} question — {what} (--question {req_id} <{}>)",
                options.join("|")
            )
        }
        ServerMsg::EgressRequest { req_id, host } => {
            format!("#{req_id} egress — {host} (--egress {req_id} allow|deny)")
        }
        ServerMsg::Update(_) | ServerMsg::Response { .. } => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn approve_parses_an_egress_answer() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(
            parse(&s(&["--egress", "4", "allow"])).unwrap(),
            Some(Answer::Egress { id: 4, allow: true })
        );
        assert_eq!(
            parse(&s(&["--egress", "4", "deny"])).unwrap(),
            Some(Answer::Egress {
                id: 4,
                allow: false
            })
        );
        assert!(parse(&s(&["--egress", "4"]))
            .unwrap_err()
            .contains("`--egress <id>` needs `allow` or `deny`"));
        let egress = ServerMsg::EgressRequest {
            req_id: 4,
            host: "example.com".into(),
        };
        assert!(Answer::Egress { id: 4, allow: true }.answers(&egress));
        assert!(!Answer::Ask { id: 4, allow: true }.answers(&egress));
    }

    async fn read_from(text: &str, limit_ms: u64) -> Result<Vec<ServerMsg>, Unready> {
        let (mut server, client) = tokio::io::duplex(4096);
        tokio::io::AsyncWriteExt::write_all(&mut server, text.as_bytes())
            .await
            .unwrap();
        let mut lines = crate::attach::line_reader(client);
        let got = until_ready(&mut lines, std::time::Duration::from_millis(limit_ms)).await;
        drop(server);
        got
    }

    #[hotl_test_macros::test]
    async fn approve_reads_the_parked_items_until_ready() {
        let text = [
            json!({"jsonrpc": "2.0", "id": 9, "method": "session/request_permission",
                "params": {"sessionId": "s", "toolCall": {"toolCallId": "e", "_meta": {"hotl.dev/egress": {"host": "example.com"}}}, "options": []}}),
            json!({"jsonrpc": "2.0", "method": "_hotl/side/ready", "params": {"parked": 1}}),
        ]
        .iter()
        .map(|m| format!("{m}\n"))
        .collect::<String>();
        let parked = read_from(&text, 2000).await.unwrap();
        assert!(
            matches!(
                parked.as_slice(),
                [ServerMsg::EgressRequest { req_id: 9, .. }]
            ),
            "{parked:?}"
        );
    }

    #[hotl_test_macros::test]
    async fn an_older_server_that_never_sends_ready_times_out() {
        let reply = format!(
            "{}\n",
            json!({"jsonrpc": "2.0", "id": 1, "result": {"protocolVersion": 1}})
        );
        assert_eq!(read_from(&reply, 100).await.unwrap_err(), Unready::TimedOut);
    }

    #[test]
    fn parse_reads_the_answer_and_refuses_anything_else() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(parse(&s(&[])).unwrap(), None);
        assert_eq!(
            parse(&s(&["--ask", "3", "allow"])).unwrap(),
            Some(Answer::Ask { id: 3, allow: true })
        );
        assert_eq!(
            parse(&s(&["--ask", "3", "deny"])).unwrap(),
            Some(Answer::Ask {
                id: 3,
                allow: false
            })
        );
        assert_eq!(
            parse(&s(&["--question", "7", "ship"])).unwrap(),
            Some(Answer::Question {
                id: 7,
                option: "ship".into()
            })
        );
        assert!(parse(&s(&["--ask", "3", "maybe"]))
            .unwrap_err()
            .contains("not `allow` or `deny`"));
        assert!(parse(&s(&["--ask", "x", "allow"]))
            .unwrap_err()
            .contains("takes a number"));
        assert_eq!(
            parse(&s(&["--ask", "3", "allow", "extra"])).unwrap_err(),
            "unknown argument `extra`"
        );
        assert_eq!(
            parse(&s(&["--bogus"])).unwrap_err(),
            "unknown argument `--bogus`"
        );
        assert!(parse(&s(&["--ask"])).unwrap_err().contains("the id"));
        assert!(parse(&s(&["--question", "7"]))
            .unwrap_err()
            .contains("option label"));
        assert_eq!(
            parse(&s(&["--nope"])).unwrap_err(),
            "unknown argument `--nope`"
        );
    }

    fn decoded(msg: Value) -> ServerMsg {
        hotl_tui::client::decode(&msg).expect("a parked request")
    }

    #[test]
    fn the_listing_names_the_flag_that_answers_each_item() {
        let ask = decoded(
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/request_permission",
            "params": {"sessionId": "s", "toolCall": {"toolCallId": "t", "title": "write Makefile"}, "options": []}}),
        );
        let line = describe(&ask);
        assert!(line.contains("#2 ask — write Makefile"), "{line}");
        assert!(line.contains("--ask 2 allow|deny"), "{line}");

        let q = decoded(
            json!({"jsonrpc": "2.0", "id": 5, "method": "elicitation/create",
            "params": {"message": "Ship?: the release", "requestedSchema": {"type": "object",
                "properties": {"answer": {"type": "string", "enum": ["ship", "redo"]}}}}}),
        );
        let line = describe(&q);
        assert!(line.contains("#5 question — Ship?: the release"), "{line}");
        assert!(line.contains("--question 5 <ship|redo>"), "{line}");

        let e = decoded(
            json!({"jsonrpc": "2.0", "id": 9, "method": "session/request_permission",
            "params": {"sessionId": "s", "toolCall": {"toolCallId": "e", "_meta": {"hotl.dev/egress": {"host": "example.com"}}}, "options": []}}),
        );
        let line = describe(&e);
        assert_eq!(line, "#9 egress — example.com (--egress 9 allow|deny)");
    }

    #[test]
    fn an_ask_answer_never_answers_an_egress_prompt_or_a_question() {
        let egress = ServerMsg::EgressRequest {
            req_id: 4,
            host: "example.com".into(),
        };
        let ask = Answer::Ask { id: 4, allow: true };
        assert!(!ask.answers(&egress));
        let question = ServerMsg::QuestionRequest {
            req_id: 4,
            question: hotl_tools::ask::Question {
                header: String::new(),
                prompt: "p".into(),
                options: Vec::new(),
                multi: false,
            },
        };
        assert!(!ask.answers(&question));
        assert!(Answer::Question {
            id: 4,
            option: "x".into()
        }
        .answers(&question));
    }
}
