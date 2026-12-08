use super::*;

mod drain_tests {
    use super::*;
    use hotl_types::TokenUsage;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt};

    async fn run_drain_events_capturing_writer(rx: mpsc::Receiver<EngineEvent>) -> Vec<String> {
        drain_with_queue(rx, PendingPrompt::default()).await
    }

    fn test_config() -> SharedConfig {
        Arc::new(std::sync::Mutex::new(crate::acp_map::ConfigState {
            model: "test-model".into(),
            plan: false,
            effort: "default".into(),
            models: Vec::new(),
            ext: false,
            context_window: 200_000,
        }))
    }

    async fn drain_with_queue(
        rx: mpsc::Receiver<EngineEvent>,
        queue: PendingPrompt,
    ) -> Vec<String> {
        drain_with(rx, queue, test_config()).await
    }

    async fn drain_with(
        rx: mpsc::Receiver<EngineEvent>,
        queue: PendingPrompt,
        config: SharedConfig,
    ) -> Vec<String> {
        let caps = ClientCaps {
            ext: true,
            ..ClientCaps::default()
        };
        drain_for(rx, queue, config, caps).await
    }

    async fn drain_for(
        rx: mpsc::Receiver<EngineEvent>,
        queue: PendingPrompt,
        config: SharedConfig,
        caps: ClientCaps,
    ) -> Vec<String> {
        let (write, mut read) = tokio::io::duplex(1 << 20);
        let writer = Writer::new(write);
        Drain {
            writer: writer.clone(),
            parked: ParkedMap::default(),
            pending_prompt: queue,
            session_id: "acp-test".into(),
            model: "test-model".into(),
            prices: Arc::default(),
            config,
            link: EngineLink {
                meter: hotl_engine::Meter::default(),
                engine: std::sync::Weak::new(),
            },
            shared_caps: Arc::new(std::sync::Mutex::new(caps)),
            calls: crate::acp_map::ToolCalls::default(),
            signal: None,
        }
        .run(rx)
        .await;
        drop(writer); // close the duplex so read_to_string sees EOF
        let mut buf = String::new();
        read.read_to_string(&mut buf).await.unwrap();
        buf.lines().map(str::to_string).collect()
    }

    #[hotl_test_macros::test]
    async fn a_prompt_reply_in_flight_survives_a_new_initialize_on_the_same_connection() {
        let book = PendingPrompt::default();
        lock_prompts(&book).ids.insert(1, json!(7));
        let (tx, rx) = mpsc::channel(4);
        tx.send(EngineEvent::TurnStarted { tags: vec![1] })
            .await
            .unwrap();
        tx.send(turn_done()).await.unwrap();
        drop(tx);
        let (write, mut read) = tokio::io::duplex(16);
        let writer = Writer::new(write);
        let mut filler = vec![b'.'; 64];
        filler.push(b'\n');
        send_line(&writer, filler).await;
        let drain = tokio::spawn(
            Drain {
                writer: writer.clone(),
                parked: ParkedMap::default(),
                pending_prompt: book,
                session_id: "acp-test".into(),
                model: "test-model".into(),
                prices: Arc::default(),
                config: test_config(),
                link: EngineLink {
                    meter: hotl_engine::Meter::default(),
                    engine: std::sync::Weak::new(),
                },
                shared_caps: Arc::new(std::sync::Mutex::new(ClientCaps::default())),
                calls: crate::acp_map::ToolCalls::default(),
                signal: None,
            }
            .run(rx),
        );
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        writer.reinitialized();
        drain.await.unwrap();
        drop(writer);
        let mut buf = String::new();
        read.read_to_string(&mut buf).await.unwrap();
        assert!(
            buf.lines()
                .any(|l| l.contains("\"id\":7") && l.contains("end_turn")),
            "{buf}"
        );
    }

    #[hotl_test_macros::test]
    async fn cancelled_replies_for_dropped_prompts_survive_a_new_initialize() {
        let book = PendingPrompt::default();
        lock_prompts(&book).ids.insert(2, json!(8));
        let (write, mut read) = tokio::io::duplex(1 << 20);
        let writer = Writer::new(write);
        let (dropped_tx, dropped) = oneshot::channel();
        let answering = answer_dropped(&writer, book, dropped);
        writer.reinitialized();
        dropped_tx.send(vec![2]).unwrap();
        answering.await;
        drop(writer);
        let mut buf = String::new();
        read.read_to_string(&mut buf).await.unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(buf.trim()).unwrap(),
            json!({"jsonrpc": "2.0", "id": 8, "result": {"stopReason": "cancelled"}})
        );
    }

    #[hotl_test_macros::test]
    async fn a_refused_prompt_is_answered_with_the_reason() {
        let book = PendingPrompt::default();
        {
            let mut b = lock_prompts(&book);
            b.ids.insert(3, json!(9));
            b.ids.insert(4, json!(10));
        }
        let (write, mut read) = tokio::io::duplex(1 << 20);
        let writer = Writer::new(write);
        let (refuse, refused) = oneshot::channel();
        let (accept, accepted) = oneshot::channel::<String>();
        let reason = "prompt not queued: 128 prompts are already waiting. Wait for the current turn, or press Esc to stop it.";
        refuse.send(reason.to_string()).unwrap();
        drop(accept);
        answer_refused(&writer, book.clone(), 3, refused).await;
        answer_refused(&writer, book.clone(), 4, accepted).await;
        drop(writer);
        let mut buf = String::new();
        read.read_to_string(&mut buf).await.unwrap();
        let reply: Value = serde_json::from_str(buf.trim()).unwrap();
        assert_eq!(reply["id"], json!(9));
        assert_eq!(reply["error"]["code"], json!(-32004));
        assert_eq!(reply["error"]["message"], json!(reason));
        let b = lock_prompts(&book);
        assert!(!b.ids.contains_key(&3));
        assert!(b.ids.contains_key(&4));
    }

    #[hotl_test_macros::test]
    async fn every_outgoing_line_parses_to_the_same_value_as_before() {
        let (write, mut read) = tokio::io::duplex(1 << 20);
        let writer = Writer::new(write);
        let mut before = Vec::new();

        let usage = SessionUpdate::UsageUpdate(UsageUpdate {
            used: 5,
            size: 10,
            cost: Some(Cost {
                amount: 0.5,
                currency: "USD".into(),
            }),
        });
        before.push(json!({"jsonrpc": "2.0", "method": "session/update", "params": to_json(&SessionNotification {
            session_id: "acp-test".into(),
            update: usage.clone(),
        })}));
        send_update(&writer, "acp-test", usage).await;

        before.push(json!({
            "jsonrpc": "2.0",
            "method": hotl_wire::ext::ext("session/update"),
            "params": {"sessionId": "acp-test", "update": {"kind": "job_done", "n": 1}},
        }));
        notify_ext(&writer, "acp-test", json!({"kind": "job_done", "n": 1})).await;

        let done = PromptResponse {
            stop_reason: hotl_wire::acp::StopReason::EndTurn,
            meta: None,
        };
        before.push(json!({"jsonrpc": "2.0", "id": 7, "result": to_json(&done)}));
        reply_ok(&writer, json!(7), &done).await;

        before.push(json!({"jsonrpc": "2.0", "id": "a", "result": {}}));
        reply_ok(&writer, json!("a"), &json!({})).await;

        before.push(json!({"jsonrpc": "2.0", "id": 8, "result": null}));
        reply_ok(&writer, json!(8), &Value::Null).await;

        before.push(json!({"jsonrpc": "2.0", "id": 9, "error": ErrorObject::new(codes::INVALID_PARAMS, "bad")}));
        reply_err(&writer, json!(9), codes::INVALID_PARAMS, "bad").await;

        before.push(json!({"jsonrpc": "2.0", "id": null, "error": ErrorObject::new(codes::INTERNAL, "gone")}));
        reply_err(&writer, Value::Null, codes::INTERNAL, "gone").await;

        reply_cancelled(&writer, json!(10)).await;
        before.push(json!({"jsonrpc": "2.0", "id": 10, "result": {"stopReason": "cancelled"}}));

        let egress = Request::Egress {
            session_id: "acp-test".into(),
            host: "example.com".into(),
        };
        let requests = [
            (ask_request("ls"), ClientCaps::default()),
            (
                ask_request("ls"),
                ClientCaps {
                    ext: true,
                    ..ClientCaps::default()
                },
            ),
            (egress, ClientCaps::default()),
            (
                question_request(&["a", "b"]),
                ClientCaps {
                    ext: true,
                    ..ClientCaps::default()
                },
            ),
            (
                question_request(&["a", "b"]),
                ClientCaps {
                    elicitation_form: true,
                    ..ClientCaps::default()
                },
            ),
        ];
        for (n, (what, caps)) in requests.iter().enumerate() {
            let id = 100 + n as u64;
            let (method, params) = match what {
                Request::Ask {
                    session_id,
                    asked,
                    options,
                } => (
                    "session/request_permission",
                    to_json(&RequestPermissionRequest {
                        session_id: session_id.clone(),
                        tool_call: asked.wire(caps),
                        options: options.clone(),
                        meta: None,
                    }),
                ),
                Request::Egress { session_id, host } => (
                    "session/request_permission",
                    to_json(&RequestPermissionRequest {
                        session_id: session_id.clone(),
                        tool_call: crate::acp_map::egress_tool_call(id, host, caps),
                        options: crate::acp_map::egress_options(),
                        meta: None,
                    }),
                ),
                Request::Question {
                    session_id,
                    question,
                } if caps.elicitation_form => (
                    "elicitation/create",
                    to_json(&crate::acp_map::question_form(
                        session_id, question, caps.ext,
                    )),
                ),
                Request::Question {
                    session_id,
                    question,
                } => (
                    "_hotl/session/request_question",
                    to_json(&RequestQuestionParams {
                        session_id: session_id.clone(),
                        header: question.header.clone(),
                        prompt: question.prompt.clone(),
                        options: question.options.clone(),
                        multi: question.multi,
                    }),
                ),
            };
            if let Some(announce) = what.announce(id, caps) {
                let sent = serde_json::from_slice::<Value>(&announce).unwrap();
                let session_id = params["sessionId"].clone();
                let call = sent["params"]["update"].clone();
                before.push(json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": session_id, "update": call}}));
                send_line(&writer, announce).await;
            }
            before.push(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
            send_line(&writer, what.build(id, caps).expect("a request")).await;
        }

        drop(writer);
        let mut buf = String::new();
        read.read_to_string(&mut buf).await.unwrap();
        let after: Vec<Value> = buf
            .lines()
            .map(|l| serde_json::from_str(l).expect("every line is JSON"))
            .collect();
        assert_eq!(after, before);
    }

    #[hotl_test_macros::test]
    async fn a_reply_is_never_written_before_stream_lines_queued_ahead_of_it() {
        let book = PendingPrompt::default();
        lock_prompts(&book).ids.insert(1, json!(7));
        let (tx, rx) = mpsc::channel(512);
        tx.send(EngineEvent::TurnStarted { tags: vec![1] })
            .await
            .unwrap();
        for n in 0..200 {
            tx.send(EngineEvent::TextDelta(format!("chunk-{n} ")))
                .await
                .unwrap();
            tx.send(EngineEvent::ThinkingDelta("t".into()))
                .await
                .unwrap();
        }
        tx.send(EngineEvent::TextDelta("the-last-chunk".into()))
            .await
            .unwrap();
        tx.send(turn_done()).await.unwrap();
        drop(tx);
        let (write, read) = tokio::io::duplex(256);
        let writer = Writer::new(write);
        let reading = tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(read).lines();
            let mut got = Vec::new();
            while let Some(line) = lines.next_line().await.unwrap() {
                tokio::time::sleep(std::time::Duration::from_micros(200)).await;
                got.push(line);
            }
            got
        });
        Drain {
            writer: writer.clone(),
            parked: ParkedMap::default(),
            pending_prompt: book,
            session_id: "acp-test".into(),
            model: "test-model".into(),
            prices: Arc::default(),
            config: test_config(),
            link: EngineLink {
                meter: hotl_engine::Meter::default(),
                engine: std::sync::Weak::new(),
            },
            shared_caps: Arc::new(std::sync::Mutex::new(ClientCaps::default())),
            calls: crate::acp_map::ToolCalls::default(),
            signal: None,
        }
        .run(rx)
        .await;
        drop(writer);
        let got = tokio::time::timeout(std::time::Duration::from_secs(20), reading)
            .await
            .expect("every line is read in time")
            .unwrap();
        let last = got
            .iter()
            .position(|l| l.contains("the-last-chunk"))
            .expect("the last chunk was written");
        let reply = got
            .iter()
            .position(|l| l.contains("\"id\":7") && l.contains("end_turn"))
            .expect("the prompt was answered");
        assert!(last < reply, "{got:?}");
    }

    #[hotl_test_macros::test]
    async fn writer_drop_rules() {
        #[derive(Debug, Clone, Copy)]
        enum Kind {
            StreamLine,
            PromptReply,
            Reply,
        }
        let table = [
            (false, false, Kind::StreamLine, true),
            (true, false, Kind::StreamLine, false),
            (false, true, Kind::StreamLine, true),
            (true, true, Kind::StreamLine, false),
            (false, false, Kind::PromptReply, true),
            (true, false, Kind::PromptReply, true),
            (false, true, Kind::PromptReply, false),
            (true, true, Kind::PromptReply, false),
            (false, false, Kind::Reply, true),
            (true, false, Kind::Reply, true),
            (false, true, Kind::Reply, true),
            (true, true, Kind::Reply, true),
        ];
        for (client_changed, connection_changed, kind, kept) in table {
            let (write, mut read) = tokio::io::duplex(16);
            let base = Writer::new(write);
            let mut filler = vec![b'.'; 64];
            filler.push(b'\n');
            send_line(&base, filler).await;
            let writer = match kind {
                Kind::StreamLine => base.streaming().stamped(),
                Kind::PromptReply => base.streaming().linked(),
                Kind::Reply => base.clone(),
            };
            send_line(&writer, b"{\"mark\":1}\n".to_vec()).await;
            if client_changed {
                base.reinitialized();
            }
            if connection_changed {
                base.connection
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            drop((base, writer));
            let mut buf = String::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                read.read_to_string(&mut buf),
            )
            .await
            .expect("the writer finishes")
            .unwrap();
            assert_eq!(
                buf.contains("mark"),
                kept,
                "client changed {client_changed}, connection changed {connection_changed}, {kind:?}"
            );
        }
    }

    #[hotl_test_macros::test]
    async fn prompts_in_flight_when_the_session_ends_are_all_answered() {
        let book = PendingPrompt::default();
        {
            let mut b = lock_prompts(&book);
            b.ids.insert(1, json!(7));
            b.ids.insert(2, json!("eight"));
            b.ids.insert(3, json!(9));
            b.cancelled.insert(3);
        }
        let parked = ParkedMap::default();
        let (ask_tx, ask_rx) = oneshot::channel();
        park(&parked, |_| {
            Parked::Ask(AskSlot {
                reply: ask_tx,
                offered: Vec::new(),
                ext: false,
                sent: Sent::to(ask_request("ls"), ShownTo::new(0)),
            })
        });
        let (question_tx, question_rx) = oneshot::channel();
        park(&parked, |_| {
            Parked::Question(QuestionSlot {
                reply: question_tx,
                form: None,
                sent: Sent::to(question_request(&["a"]), ShownTo::new(0)),
            })
        });
        let (egress_tx, egress_rx) = oneshot::channel();
        park(&parked, |_| {
            Parked::Egress(EgressSlot {
                reply: egress_tx,
                sent: Sent::to(
                    Request::Egress {
                        session_id: "acp-test".into(),
                        host: "example.com".into(),
                    },
                    ShownTo::new(0),
                ),
            })
        });
        let (tx, rx) = mpsc::channel(4);
        tx.send(EngineEvent::TurnStarted { tags: vec![1] })
            .await
            .unwrap();
        drop(tx);
        let (write, mut read) = tokio::io::duplex(1 << 20);
        let writer = Writer::new(write);
        Drain {
            writer: writer.clone(),
            parked: parked.clone(),
            pending_prompt: book.clone(),
            session_id: "acp-test".into(),
            model: "test-model".into(),
            prices: Arc::default(),
            config: test_config(),
            link: EngineLink {
                meter: hotl_engine::Meter::default(),
                engine: std::sync::Weak::new(),
            },
            shared_caps: Arc::new(std::sync::Mutex::new(ClientCaps::default())),
            calls: crate::acp_map::ToolCalls::default(),
            signal: None,
        }
        .run(rx)
        .await;
        drop(writer);
        let mut buf = String::new();
        read.read_to_string(&mut buf).await.unwrap();
        let answers: Vec<Value> = buf
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let gone = |id: Value| json!({"jsonrpc": "2.0", "id": id, "error": {"code": codes::INTERNAL, "message": SESSION_GONE}});
        assert_eq!(
            answers,
            vec![gone(json!(7)), gone(json!("eight")), gone(json!(9))]
        );
        assert!(lock_prompts(&book).ids.is_empty());
        assert_eq!(ask_rx.await.unwrap(), AskReply::Deny { message: None });
        assert_eq!(
            question_rx.await.unwrap(),
            hotl_types::QuestionAnswer::NoHuman
        );
        assert_eq!(
            egress_rx.await.unwrap(),
            hotl_tools::net::EgressDecision::NoAnswer
        );
    }

    fn turn_done() -> EngineEvent {
        EngineEvent::TurnDone {
            outcome: Outcome::Done { text: "ok".into() },
            usage: TokenUsage::default(),
            mispredictions: 0,
        }
    }

    #[hotl_test_macros::test]
    async fn a_turn_cancelled_by_the_client_answers_cancelled_whatever_its_outcome() {
        let book = PendingPrompt::default();
        {
            let mut b = lock_prompts(&book);
            b.ids.insert(1, json!(7));
            b.cancelled.insert(1);
        }
        let (tx, rx) = mpsc::channel(4);
        tx.send(EngineEvent::TurnStarted { tags: vec![1] })
            .await
            .unwrap();
        tx.send(EngineEvent::TurnDone {
            outcome: Outcome::Error {
                message: "stream aborted".into(),
            },
            usage: TokenUsage::default(),
            mispredictions: 0,
        })
        .await
        .unwrap();
        drop(tx);
        let lines = drain_with_queue(rx, book.clone()).await;
        let reply: Value = serde_json::from_str(lines.last().unwrap()).unwrap();
        assert_eq!(
            reply,
            json!({"jsonrpc": "2.0", "id": 7, "result": {"stopReason": "cancelled"}})
        );
        let b = lock_prompts(&book);
        assert!(b.cancelled.is_empty() && b.ids.is_empty());
    }

    #[hotl_test_macros::test]
    async fn a_turn_that_names_no_prompt_answers_nobody() {
        let book = PendingPrompt::default();
        lock_prompts(&book).ids.insert(1, json!(7));
        let (tx, rx) = mpsc::channel(4);
        tx.send(EngineEvent::TurnStarted { tags: Vec::new() })
            .await
            .unwrap();
        tx.send(EngineEvent::TurnDone {
            outcome: Outcome::Done { text: "x".into() },
            usage: TokenUsage::default(),
            mispredictions: 0,
        })
        .await
        .unwrap();
        drop(tx);
        let lines = drain_with_queue(rx, book.clone()).await;
        let answers: Vec<&String> = lines.iter().filter(|l| l.contains("\"id\":7")).collect();
        assert_eq!(answers.len(), 1, "{lines:?}");
        assert!(answers[0].contains(SESSION_GONE), "{lines:?}");
        assert!(
            lines.iter().any(|l| l.contains("usage_update")),
            "{lines:?}"
        );
    }

    #[hotl_test_macros::test]
    async fn a_fallback_lasts_one_turn_and_never_becomes_the_model_option() {
        let (tx, rx) = mpsc::channel(8);
        tx.send(EngineEvent::FallbackModel {
            model: "backup".into(),
        })
        .await
        .unwrap();
        tx.send(turn_done()).await.unwrap();
        drop(tx);
        let config = test_config();
        let lines = drain_with(rx, PendingPrompt::default(), Arc::clone(&config)).await;
        assert!(
            lines.iter().all(|l| !l.contains("config_option_update")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|l| l.contains("_hotl/session/update") && l.contains("fallback_model")),
            "{lines:?}"
        );
        let options = crate::acp_map::config_options(&lock_config(&config));
        let model = serde_json::to_value(&options[0]).unwrap();
        assert_eq!(model["currentValue"], "test-model");
    }

    /// 0033 Task 2: a burst already sitting in the queue folds into ONE
    /// frame — one JSON line, one flush, one client parse.
    #[hotl_test_macros::test]
    async fn queued_text_deltas_coalesce_into_one_update() {
        let (tx, rx) = mpsc::channel(64);
        for chunk in ["a", "b", "c"] {
            tx.send(EngineEvent::TextDelta(chunk.into())).await.unwrap();
        }
        tx.send(turn_done()).await.unwrap();
        drop(tx);
        let lines = run_drain_events_capturing_writer(rx).await;
        let updates: Vec<_> = lines.iter().filter(|l| l.contains("text_delta")).collect();
        assert_eq!(updates.len(), 1, "burst must fold: {lines:?}");
        assert!(updates[0].contains("\"text\":\"abc\""), "{updates:?}");
    }

    /// 0062 T1: a queued burst of one child's prose is one frame; a chunk
    /// from a different child ends the fold, in order.
    #[hotl_test_macros::test]
    async fn queued_child_text_coalesces_per_parent() {
        let standard = ClientCaps {
            ext: true,
            ..ClientCaps::default()
        };
        let frames_only = ClientCaps {
            frames_only: true,
            ..standard
        };
        for caps in [standard, frames_only] {
            let (tx, rx) = mpsc::channel(64);
            for id in ["s1", "s2"] {
                tx.send(EngineEvent::ToolStart {
                    id: id.into(),
                    name: "spawn".into(),
                    summary: "spawn".into(),
                    input: json!({"prompt": "look"}),
                })
                .await
                .unwrap();
            }
            for (p, t) in [("s1", "a"), ("s1", "b"), ("s2", "c"), ("s1", "d")] {
                tx.send(EngineEvent::ChildText {
                    parent_id: p.into(),
                    text: t.into(),
                })
                .await
                .unwrap();
            }
            tx.send(turn_done()).await.unwrap();
            drop(tx);
            let lines = drain_for(rx, PendingPrompt::default(), test_config(), caps).await;
            let frames: Vec<_> = lines.iter().filter(|l| l.contains("child_text")).collect();
            assert_eq!(frames.len(), 3, "s1 burst folds, s2 splits it: {lines:?}");
            assert!(
                frames[0].contains("\"parent_id\":\"s1\"") && frames[0].contains("\"text\":\"ab\""),
                "{frames:?}"
            );
            assert!(
                frames[1].contains("\"parent_id\":\"s2\"") && frames[1].contains("\"text\":\"c\""),
                "{frames:?}"
            );
            assert!(
                frames[2].contains("\"parent_id\":\"s1\"") && frames[2].contains("\"text\":\"d\""),
                "{frames:?}"
            );
            if caps.frames_only {
                for line in lines
                    .iter()
                    .filter(|l| l.contains("\"s1\"") || l.contains("\"s2\""))
                {
                    assert!(line.contains("\"_hotl/session/update\""), "{line}");
                    assert!(!line.contains("\"content\""), "{line}");
                }
            }
        }
    }

    /// Only *adjacent same-kind* deltas merge — a cross-kind event ends the
    /// fold and everything stays in order.
    #[hotl_test_macros::test]
    async fn a_cross_kind_event_ends_the_fold_in_order() {
        let (tx, rx) = mpsc::channel(64);
        tx.send(EngineEvent::TextDelta("a".into())).await.unwrap();
        tx.send(EngineEvent::TextDelta("b".into())).await.unwrap();
        tx.send(EngineEvent::ToolStart {
            id: "t1".into(),
            name: "bash".into(),
            summary: "ls".into(),
            input: serde_json::Value::Null,
        })
        .await
        .unwrap();
        tx.send(EngineEvent::TextDelta("c".into())).await.unwrap();
        tx.send(EngineEvent::ThinkingDelta("t1".into()))
            .await
            .unwrap();
        tx.send(EngineEvent::ThinkingDelta("t2".into()))
            .await
            .unwrap();
        tx.send(turn_done()).await.unwrap();
        drop(tx);
        let lines = run_drain_events_capturing_writer(rx).await;
        let kinds: Vec<&str> = lines
            .iter()
            .filter_map(|l| {
                let v: Value = serde_json::from_str(l).ok()?;
                match v["params"]["update"]["_meta"][crate::acp_map::META_FRAME]["type"].as_str()? {
                    "text_delta" => Some("text"),
                    "thinking_delta" => Some("thinking"),
                    "tool_start" => Some("tool"),
                    _ => None,
                }
            })
            .collect();
        assert_eq!(kinds, ["text", "tool", "text", "thinking"], "{lines:?}");
        assert!(lines.iter().any(|l| l.contains("\"text\":\"ab\"")));
        assert!(lines.iter().any(|l| l.contains("\"text\":\"t1t2\"")));
    }
}

mod parked_tests {
    use super::*;

    fn connection() -> Connection {
        let writer = Writer::new(tokio::io::sink());
        let info = ServerInfo {
            skills: Vec::new(),
            workflows: Vec::new(),
            workflows_report: || json!({"runs": []}),
            default_mode: "ask".into(),
            default_plan: false,
            context_window: 200_000,
            stream_idle_secs: 90,
            model_resolver: None,
            key_available: true,
            sessions_dir: None,
            fallback_models: Vec::new(),
            model: "m".into(),
        };
        let mut connection = Connection::new(writer, Box::new(|_| Err("no".into())), info, None);
        connection.set_client_caps(ClientCaps {
            ext: true,
            elicitation_form: true,
            ..ClientCaps::default()
        });
        connection
    }

    fn parked_values(connection: &Connection) -> Vec<Value> {
        connection
            .parked_requests()
            .iter()
            .map(|line| serde_json::from_slice(line).expect("a parked request is JSON"))
            .collect()
    }

    fn sent_at(what: Request, at: std::time::Instant) -> Sent {
        Sent {
            what,
            at,
            client: ShownTo::new(u64::MAX),
        }
    }

    fn ask(at: std::time::Instant) -> (AskSlot, oneshot::Receiver<AskReply>) {
        let (reply, rx) = oneshot::channel();
        (
            AskSlot {
                reply,
                offered: crate::acp_map::ask_options("bash: ls", false),
                ext: true,
                sent: sent_at(ask_request("bash: ls"), at),
            },
            rx,
        )
    }

    fn two_hours_ago() -> std::time::Instant {
        std::time::Instant::now() - std::time::Duration::from_secs(7200)
    }

    #[hotl_test_macros::test]
    async fn only_asks_past_the_deadline_are_denied_and_the_denial_says_why() {
        let connection = connection();
        let (old, old_rx) = ask(two_hours_ago());
        let (fresh, fresh_rx) = ask(std::time::Instant::now());
        park(&connection.parked, |_| Parked::Ask(old));
        park(&connection.parked, |_| Parked::Ask(fresh));
        assert_eq!(
            connection.expire_parked(std::time::Duration::from_secs(3600)),
            vec![1]
        );
        match old_rx.await.expect("the expired ask was answered") {
            AskReply::Deny { message } => assert_eq!(
                message.as_deref(),
                Some("expired after 3600 s with no human")
            ),
            other => panic!("{other:?}"),
        }
        assert_eq!(connection.parked.len(), 1);
        let parked = parked_values(&connection);
        assert_eq!(parked.len(), 2);
        assert_eq!(parked[0]["params"]["update"]["sessionUpdate"], "tool_call");
        assert_eq!(parked[1]["id"], 2);
        drop(fresh_rx);
        assert!(connection.parked_requests().is_empty());
    }

    #[hotl_test_macros::test]
    async fn an_expired_egress_ask_is_no_answer_not_a_session_deny() {
        let connection = connection();
        let (reply, rx) = oneshot::channel();
        park(&connection.parked, |_| {
            Parked::Egress(EgressSlot {
                reply,
                sent: sent_at(
                    Request::Egress {
                        session_id: "s".into(),
                        host: "example.com".into(),
                    },
                    two_hours_ago(),
                ),
            })
        });
        assert_eq!(
            connection.expire_parked(std::time::Duration::from_secs(3600)),
            vec![1]
        );
        assert_eq!(
            rx.await.expect("the expired egress ask was answered"),
            hotl_tools::net::EgressDecision::NoAnswer
        );
    }

    #[hotl_test_macros::test]
    async fn a_parked_question_expires_like_an_ask() {
        let connection = connection();
        let (ask_slot, ask_rx) = ask(two_hours_ago());
        let (old_tx, old_rx) = oneshot::channel();
        let (fresh_tx, fresh_rx) = oneshot::channel();
        park(&connection.parked, |_| Parked::Ask(ask_slot));
        park(&connection.parked, |_| {
            Parked::Question(QuestionSlot {
                reply: old_tx,
                form: None,
                sent: sent_at(question_request(&[]), two_hours_ago()),
            })
        });
        let fresh = park(&connection.parked, |_| {
            Parked::Question(QuestionSlot {
                reply: fresh_tx,
                form: None,
                sent: sent_at(question_request(&[]), std::time::Instant::now()),
            })
        })
        .expect("the fresh question is parked");
        assert_eq!(
            connection.expire_parked(std::time::Duration::ZERO),
            Vec::<u64>::new(),
            "a zero expiry never expires anything"
        );
        assert_eq!(
            connection.expire_parked(std::time::Duration::from_secs(3600)),
            vec![1, 2]
        );
        assert!(matches!(ask_rx.await, Ok(AskReply::Deny { .. })));
        assert_eq!(
            old_rx.await.expect("the expired question was answered"),
            hotl_types::QuestionAnswer::NoHuman
        );
        let parked = parked_values(&connection);
        assert_eq!(parked.len(), 1);
        assert_eq!(parked[0]["method"], "elicitation/create");
        assert_eq!(parked[0]["id"], fresh);
        drop(fresh_rx);
    }

    fn line_values(buf: &[u8]) -> Vec<Value> {
        buf.split(|b| *b == b'\n')
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_slice(l).expect("a line is JSON"))
            .collect()
    }

    #[hotl_test_macros::test]
    async fn an_ask_reads_the_file_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("old.txt"), "before\n").unwrap();
        let parked = ParkedMap::default();
        let (tx, rx) = mpsc::channel(4);
        let (reply, reply_rx) = oneshot::channel();
        tx.send(EngineEvent::Ask {
            summary: "write old.txt".into(),
            protected_why: None,
            call_id: "w1".into(),
            tool: "write".into(),
            input: json!({"path": "old.txt", "content": "after\n"}),
            origin: hotl_engine::AskOrigin::Tool,
            session_grant: None,
            reply,
        })
        .await
        .unwrap();
        let (write, read) = tokio::io::duplex(1 << 20);
        let writer = Writer::new(write);
        let caps = ClientCaps {
            ext: true,
            ..ClientCaps::default()
        };
        let drain = tokio::spawn(
            Drain {
                writer: writer.clone(),
                parked: Arc::clone(&parked),
                pending_prompt: PendingPrompt::default(),
                session_id: "s".into(),
                model: "m".into(),
                prices: Arc::default(),
                config: Arc::new(std::sync::Mutex::new(crate::acp_map::ConfigState {
                    model: "m".into(),
                    plan: false,
                    effort: "default".into(),
                    models: Vec::new(),
                    ext: false,
                    context_window: 200_000,
                })),
                link: EngineLink {
                    meter: hotl_engine::Meter::default(),
                    engine: std::sync::Weak::new(),
                },
                shared_caps: Arc::new(std::sync::Mutex::new(caps)),
                calls: crate::acp_map::ToolCalls::rooted(dir.path()),
                signal: None,
            }
            .run(rx),
        );
        let mut lines = tokio::io::AsyncBufReadExt::lines(tokio::io::BufReader::new(read));
        let request = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let line = lines.next_line().await.unwrap().expect("a line");
                let value: Value = serde_json::from_str(&line).unwrap();
                if value["method"] == "session/request_permission" {
                    return value;
                }
            }
        })
        .await
        .expect("the ask was sent");
        assert_eq!(
            request["params"]["toolCall"]["content"][0]["oldText"],
            "before\n"
        );
        std::fs::write(dir.path().join("old.txt"), "changed on disk\n").unwrap();
        let mut rebuilt = Vec::new();
        parked.each_mut(|id, slot| {
            rebuilt.extend(slot.sent().what.build(id, &ClientCaps::default()));
        });
        let rebuilt = line_values(&rebuilt.concat());
        assert_eq!(rebuilt.len(), 1);
        assert_eq!(
            rebuilt[0]["params"]["toolCall"]["content"][0]["oldText"], "before\n",
            "a rebuilt ask uses the text read when the ask arrived"
        );
        assert!(!rebuilt[0].to_string().contains("changed on disk"));
        drop(tx);
        tokio::time::timeout(std::time::Duration::from_secs(10), drain)
            .await
            .expect("the drain ends when its events end")
            .unwrap();
        drop(reply_rx);
    }

    #[hotl_test_macros::test]
    async fn a_parked_ask_is_rebuilt_for_a_client_with_different_capabilities() {
        let mut connection = connection();
        let input = json!({"path": "a.rs", "old_string": "x", "new_string": "y"});
        let view = crate::acp_map::AskView {
            call_id: "e1",
            tool: "edit",
            input: &input,
            summary: "edit a.rs",
            protected_why: Some("a protected file"),
            session_grant: None,
        };
        let asked = crate::acp_map::ToolCalls::rooted("/r").asked(&view, None);
        let (reply, _rx) = oneshot::channel();
        park(&connection.parked, |_| {
            Parked::Ask(AskSlot {
                reply,
                offered: crate::acp_map::ask_options("edit a.rs", false),
                ext: true,
                sent: sent_at(
                    Request::Ask {
                        session_id: "s".into(),
                        asked: Box::new(asked),
                        options: crate::acp_map::ask_options("edit a.rs", false),
                    },
                    std::time::Instant::now(),
                ),
            })
        });
        connection.set_client_caps(ClientCaps::default());
        let plain = parked_values(&connection);
        let call = &plain[1]["params"]["toolCall"];
        assert_eq!(call["title"], "edit a.rs — a protected file");
        assert!(call.get("_meta").is_none(), "{call}");
        assert_eq!(call["content"][0]["oldText"], "x");
        connection.writer.reinitialized();
        connection.set_client_caps(ClientCaps {
            ext: true,
            ..ClientCaps::default()
        });
        let ext = parked_values(&connection);
        let call = &ext[1]["params"]["toolCall"];
        assert_eq!(call["title"], "edit a.rs");
        assert_eq!(
            call["_meta"][crate::acp_map::META_ASK]["diff"],
            json!([{"op": "del", "text": "x"}, {"op": "add", "text": "y"}])
        );
        assert_eq!(call["content"][0]["newText"], "y");
    }
}

fn ask_request(summary: &str) -> Request {
    let input = json!({"command": "ls"});
    let view = crate::acp_map::AskView {
        call_id: "c1",
        tool: "bash",
        input: &input,
        summary,
        protected_why: None,
        session_grant: None,
    };
    let mut calls = crate::acp_map::ToolCalls::default();
    Request::Ask {
        session_id: "s".into(),
        asked: Box::new(calls.asked(&view, None)),
        options: crate::acp_map::ask_options(summary, false),
    }
}

fn question_request(labels: &[&str]) -> Request {
    Request::Question {
        session_id: "s".into(),
        question: hotl_types::Question {
            header: "h".into(),
            prompt: "p".into(),
            options: labels
                .iter()
                .map(|l| hotl_types::QuestionOption {
                    label: l.to_string(),
                    description: None,
                })
                .collect(),
            multi: false,
        },
    }
}

mod question_reply_tests {
    use super::*;

    #[test]
    fn a_permission_shaped_reply_to_a_question_is_no_human() {
        let (tx, _rx) = oneshot::channel();
        let slot = QuestionSlot {
            reply: tx,
            form: Some(FormAsk {
                offered: vec!["MVP".into()],
                multi: false,
            }),
            sent: Sent {
                what: question_request(&["MVP"]),
                at: std::time::Instant::now(),
                client: ShownTo::new(0),
            },
        };
        let msg =
            json!({"id": 1, "result": {"outcome": {"outcome": "selected", "optionId": "allow"}}});
        assert_eq!(
            question_reply_of(&msg, &slot),
            hotl_types::QuestionAnswer::NoHuman
        );
    }
}

mod ask_reply_tests {
    use super::*;

    fn slot(summary: &str, ext: bool) -> (AskSlot, oneshot::Receiver<AskReply>) {
        let (reply, rx) = oneshot::channel();
        (
            AskSlot {
                reply,
                offered: crate::acp_map::ask_options(summary, false),
                ext,
                sent: Sent {
                    what: ask_request(summary),
                    at: std::time::Instant::now(),
                    client: ShownTo::new(0),
                },
            },
            rx,
        )
    }

    #[test]
    fn documented_client_replies_parse_and_validate() {
        use hotl_types::QuestionAnswer;
        let (ext, _rx) = slot("bash [sandboxed:seatbelt]: cat ~/.ssh/id", true);
        let answer = |result: Value| ask_reply_of(&json!({"id": 1, "result": result}), &ext);
        let examples = [
            json!({"outcome": {"outcome": "selected", "optionId": "allow"}}),
            json!({"outcome": {"outcome": "selected", "optionId": "allow-secret-reads"}}),
            json!({"outcome": {"outcome": "selected", "optionId": "deny"}, "_meta": {"hotl.dev/reply": {"message": "no"}}}),
            json!({"outcome": {"outcome": "selected", "optionId": "allow"}, "_meta": {"hotl.dev/reply": {"respond": "use main"}}}),
            json!({"outcome": {"outcome": "selected", "optionId": "allow"}, "_meta": {"hotl.dev/reply": {"input": {"command": "ls"}}}}),
            json!({"outcome": {"outcome": "cancelled"}}),
        ];
        assert_eq!(answer(examples[0].clone()), AskReply::Allow);
        assert_eq!(answer(examples[1].clone()), AskReply::AllowWithSecretReads);
        assert_eq!(
            answer(examples[2].clone()),
            AskReply::Deny {
                message: Some("no".into())
            }
        );
        assert_eq!(
            answer(examples[3].clone()),
            AskReply::Respond {
                content: "use main".into()
            }
        );
        assert_eq!(
            answer(examples[4].clone()),
            AskReply::AllowEdited {
                input: json!({"command": "ls"})
            }
        );
        assert_eq!(
            answer(examples[5].clone()),
            AskReply::Deny { message: None }
        );
        let q = |v: Value| question_answer_from_result(Some(&v));
        assert_eq!(
            q(json!({"selected": ["MVP"]})),
            QuestionAnswer::Selected(vec!["MVP".into()])
        );
        assert_eq!(
            q(json!({"freeText": "later"})),
            QuestionAnswer::FreeText("later".into())
        );
        let schema = crate::acp_ext::schema();
        let defs = &schema["$defs"];
        let mut cases: Vec<(&str, Value)> = examples
            .iter()
            .filter_map(|e| e.pointer("/_meta/hotl.dev~1reply"))
            .map(|r| ("Reply", r.clone()))
            .collect();
        assert_eq!(cases.len(), 3);
        cases.push(("QuestionReply", json!({"selected": ["MVP"]})));
        cases.push(("QuestionReply", json!({"freeText": "later"})));
        for (def, example) in cases {
            let mut sub = defs[def].clone();
            sub["$defs"] = defs.clone();
            let v = jsonschema::validator_for(&sub).expect("a valid schema");
            assert!(v.is_valid(&example), "{def} rejects {example}");
        }
    }

    #[test]
    fn a_reply_that_is_not_a_permission_response_denies() {
        let (plain, _rx) = slot("bash: ls", false);
        for msg in [
            json!({"id": 1}),
            json!({"id": 1, "error": {"code": -32603, "message": "x"}}),
            json!({"id": 1, "result": {"allow": true}}),
            json!({"id": 1, "result": {"outcome": {"outcome": "maybe"}}}),
            json!({"id": 1, "result": {"outcome": {"outcome": "selected"}}}),
        ] {
            assert_eq!(
                ask_reply_of(&msg, &plain),
                AskReply::Deny { message: None },
                "{msg}"
            );
        }
    }

    #[test]
    fn an_egress_reply_allows_on_allow_denies_on_deny_and_is_no_answer_otherwise() {
        use hotl_tools::net::EgressDecision;
        let decide = |result: Value| egress_decision_of(&json!({"id": 1, "result": result}));
        assert_eq!(
            decide(json!({"outcome": {"outcome": "selected", "optionId": "allow"}})),
            EgressDecision::Allow
        );
        assert_eq!(
            decide(json!({"outcome": {"outcome": "selected", "optionId": "deny"}})),
            EgressDecision::Deny
        );
        for result in [
            json!({"outcome": {"outcome": "selected", "optionId": "allow-secret-reads"}}),
            json!({"outcome": {"outcome": "cancelled"}}),
            json!({"allow": true}),
        ] {
            assert_eq!(decide(result.clone()), EgressDecision::NoAnswer, "{result}");
        }
        assert_eq!(
            egress_decision_of(&json!({"id": 1})),
            EgressDecision::NoAnswer
        );
        assert_eq!(
            egress_decision_of(&json!({"id": 1, "error": {"code": -32603, "message": "x"}})),
            EgressDecision::NoAnswer
        );
    }
}

mod line_tests {
    use super::*;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

    const LIMIT: Duration = Duration::from_secs(20);

    fn info() -> ServerInfo {
        ServerInfo {
            skills: Vec::new(),
            workflows: Vec::new(),
            workflows_report: || json!({"runs": []}),
            default_mode: "ask".into(),
            default_plan: false,
            context_window: 200_000,
            stream_idle_secs: 90,
            model_resolver: None,
            key_available: true,
            sessions_dir: None,
            fallback_models: Vec::new(),
            model: "m".into(),
        }
    }

    struct Peer {
        write: WriteHalf<DuplexStream>,
        lines: tokio::io::Lines<BufReader<ReadHalf<DuplexStream>>>,
    }

    impl Peer {
        fn start() -> Peer {
            let (client, server) = tokio::io::duplex(64 * 1024);
            let (read, write) = tokio::io::split(server);
            tokio::spawn(serve(
                read,
                write,
                Box::new(|_| Err("no".into())),
                info(),
                None,
                None,
            ));
            let (read, write) = tokio::io::split(client);
            Peer {
                write,
                lines: BufReader::new(read).lines(),
            }
        }

        async fn raw(&mut self, bytes: &[u8]) {
            tokio::time::timeout(LIMIT, self.write.write_all(bytes))
                .await
                .expect("the server keeps reading")
                .unwrap();
        }

        async fn initialize(&mut self, id: u64) {
            let line = json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": {"protocolVersion": 1}});
            self.raw(format!("{line}\n").as_bytes()).await;
        }

        async fn next(&mut self) -> Value {
            let line = tokio::time::timeout(LIMIT, self.lines.next_line())
                .await
                .expect("a reply in time")
                .unwrap()
                .expect("the server is still there");
            serde_json::from_str(&line).unwrap()
        }

        async fn served(&mut self, id: u64) {
            self.initialize(id).await;
            let reply = self.next().await;
            assert_eq!(reply["id"], json!(id), "{reply}");
            assert!(reply.get("result").is_some(), "{reply}");
        }
    }

    fn refusal(code: i64, message: &str) -> Value {
        json!({"jsonrpc": "2.0", "id": null, "error": {"code": code, "message": message}})
    }

    #[hotl_test_macros::test]
    async fn a_line_that_is_not_utf8_gets_a_parse_error_and_the_next_request_is_served() {
        let mut peer = Peer::start();
        peer.raw(b"\xff\xfe\n").await;
        assert_eq!(
            peer.next().await,
            refusal(-32700, "parse error: the line is not valid JSON")
        );
        peer.raw(b"{not json\n").await;
        assert_eq!(
            peer.next().await,
            refusal(-32700, "parse error: the line is not valid JSON")
        );
        peer.served(7).await;
    }

    #[hotl_test_macros::test]
    async fn an_over_long_line_gets_an_error_and_the_connection_stays_open() {
        let mut peer = Peer::start();
        let mut big = vec![b'x'; hotl_rpc::SERVER_LINE_MAX + 1];
        big.push(b'\n');
        peer.raw(&big).await;
        drop(big);
        assert_eq!(
            peer.next().await,
            refusal(-32600, "message too large: over 67108864 bytes on one line")
        );
        peer.served(8).await;
    }

    #[hotl_test_macros::test]
    async fn a_batch_is_refused_by_name() {
        let mut peer = Peer::start();
        peer.raw(b"[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}]\n")
            .await;
        assert_eq!(
            peer.next().await,
            refusal(-32600, "batch requests are not supported")
        );
        peer.raw(b"42\n").await;
        assert_eq!(
            peer.next().await,
            refusal(-32600, "invalid request: not a JSON object")
        );
        peer.served(9).await;
    }

    #[hotl_test_macros::test]
    async fn a_cancel_with_an_id_is_answered_with_null() {
        let mut peer = Peer::start();
        peer.raw(b"{\"jsonrpc\":\"2.0\",\"id\":\"c1\",\"method\":\"session/cancel\",\"params\":{\"sessionId\":\"s1\"}}\n")
            .await;
        assert_eq!(
            peer.next().await,
            json!({"jsonrpc": "2.0", "id": "c1", "result": null})
        );
    }

    #[hotl_test_macros::test]
    async fn a_cancel_without_an_id_is_not_answered() {
        let mut peer = Peer::start();
        peer.raw(b"{\"jsonrpc\":\"2.0\",\"method\":\"session/cancel\",\"params\":{\"sessionId\":\"s1\"}}\n")
            .await;
        peer.served(10).await;
    }
}

mod stall_tests {
    use super::*;
    use hotl_provider::{ScriptedProvider, StreamEvent};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn info() -> ServerInfo {
        ServerInfo {
            skills: Vec::new(),
            workflows: Vec::new(),
            workflows_report: || json!({"runs": []}),
            default_mode: "ask".into(),
            default_plan: false,
            context_window: 200_000,
            stream_idle_secs: 90,
            model_resolver: None,
            key_available: true,
            sessions_dir: None,
            fallback_models: Vec::new(),
            model: "m".into(),
        }
    }

    fn long_stream() -> Vec<Result<StreamEvent, hotl_provider::ProviderError>> {
        let mut events = vec![
            Ok(StreamEvent::Started { request_id: None }),
            Ok(StreamEvent::BlockStart {
                index: 0,
                kind: "text".into(),
            }),
        ];
        for _ in 0..400 {
            events.push(Ok(StreamEvent::TextDelta {
                index: 0,
                text: "x".repeat(512),
            }));
        }
        ScriptedProvider::hang_after(events)
    }

    fn factory() -> SessionFactory {
        factory_ending(false)
    }

    fn factory_ending(gone: bool) -> SessionFactory {
        Box::new(move |spec| {
            let name = match spec {
                SessionSpec::New { name, .. }
                | SessionSpec::Load { name, .. }
                | SessionSpec::Fork { name, .. } => name,
            };
            let log =
                hotl_store::SessionLog::create_ephemeral("m", None, hotl_store::Masker::empty(), 0)
                    .expect("log");
            let session_id = log.session_id.clone();
            Ok(SessionOpen {
                history: Vec::new(),
                memory_mode: None,
                worktree: None,
                lease: None,
                color: None,
                handle: spawn(gone, {
                    let mut deps = hotl_testkit::session_deps(
                        Arc::new(ScriptedProvider::new(vec![long_stream()])),
                        log,
                    );
                    deps.system = "sys".into();
                    deps.cwd = std::env::temp_dir();
                    deps.config = hotl_engine::EngineConfig {
                        max_turns: 6,
                        ..Default::default()
                    };
                    deps
                }),
                name,
                mode: "ask".to_string(),
                plan: false,
                default_effort: None,
                effort_schedule: None,
                goal: None,
                todos: Vec::new(),
                effort: None,
                previous_model: None,
                session_id,
                warnings: Vec::new(),
                mcp_warnings: Vec::new(),
                title: None,
                model: None,
            })
        })
    }

    fn spawn(gone: bool, deps: hotl_engine::SessionDeps) -> SessionHandle {
        if !gone {
            return hotl_engine::spawn_session(deps);
        }
        let (cmd, unread) = hotl_engine::session_channel();
        drop(unread);
        let (ended, commands) = hotl_engine::session_channel();
        drop(ended);
        hotl_engine::spawn_session_with(deps, cmd, commands)
    }

    #[hotl_test_macros::test]
    async fn a_prompt_sent_after_the_session_ended_gets_an_error() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (sread, swrite) = tokio::io::split(server);
        tokio::spawn(serve(
            sread,
            swrite,
            factory_ending(true),
            info(),
            None,
            None,
        ));
        let (cread, mut cwrite) = tokio::io::split(client);
        let mut lines = BufReader::new(cread).lines();
        let mut answer = async |id: u64| -> Value {
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let line = lines.next_line().await.expect("read").expect("a line");
                    let msg: Value = serde_json::from_str(&line).expect("json");
                    if msg["id"] == id {
                        return msg;
                    }
                }
            })
            .await
            .expect("answered in time")
        };
        send_line(
            &mut cwrite,
            json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd": std::env::temp_dir(), "mcpServers": []}}),
        )
        .await;
        assert!(answer(1).await.get("result").is_some());
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        send_line(
            &mut cwrite,
            json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"prompt":[{"type":"text","text":"go"}]}}),
        )
        .await;
        assert_eq!(
            answer(2).await,
            json!({"jsonrpc": "2.0", "id": 2, "error": {"code": codes::INTERNAL, "message": SESSION_GONE}})
        );
    }

    async fn send_line(w: &mut (impl AsyncWrite + Unpin), v: Value) {
        let mut line = v.to_string();
        line.push('\n');
        w.write_all(line.as_bytes()).await.expect("write");
        w.flush().await.expect("flush");
    }

    #[hotl_test_macros::test]
    async fn a_client_that_writes_without_reading_does_not_stop_the_server_reading() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (sread, swrite) = tokio::io::split(server);
        tokio::spawn(serve(sread, swrite, factory(), info(), None, None));
        let (cread, mut cwrite) = tokio::io::split(client);
        let mut lines = BufReader::new(cread).lines();

        send_line(
            &mut cwrite,
            json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd": std::env::temp_dir(), "mcpServers": []}}),
        )
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let line = lines.next_line().await.expect("read").expect("a line");
                let msg: Value = serde_json::from_str(&line).expect("json");
                if msg["id"] == 1 {
                    break;
                }
            }
        })
        .await
        .expect("session/new answered");

        send_line(
            &mut cwrite,
            json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"prompt":[{"type":"text","text":"go"}]}}),
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        send_line(
            &mut cwrite,
            json!({"jsonrpc":"2.0","id":3,"method":"_hotl/session/jobs","params":{}}),
        )
        .await;
        let big = json!({"jsonrpc":"2.0","id":4,"method":"_hotl/session/steer","params":{"text":"y".repeat(200 * 1024)}});
        let wrote = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            send_line(&mut cwrite, big),
        )
        .await;
        assert!(
            wrote.is_ok(),
            "the server stopped reading while its own output was not being read"
        );
        drop(lines);
    }

    #[hotl_test_macros::test]
    async fn a_client_that_never_reads_ends_serve_with_client_not_reading() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (sread, swrite) = tokio::io::split(server);
        let served = tokio::spawn(serve(
            sread,
            swrite,
            factory(),
            info(),
            None,
            Some(std::time::Duration::from_millis(300)),
        ));
        let (cread, mut cwrite) = tokio::io::split(client);
        let mut lines = BufReader::new(cread).lines();
        send_line(
            &mut cwrite,
            json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd": std::env::temp_dir(), "mcpServers": []}}),
        )
        .await;
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let line = lines.next_line().await.expect("read").expect("a line");
                let msg: Value = serde_json::from_str(&line).expect("json");
                if msg["id"] == 1 {
                    break;
                }
            }
        })
        .await
        .expect("session/new answered");
        send_line(
            &mut cwrite,
            json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"prompt":[{"type":"text","text":"go"}]}}),
        )
        .await;
        let end = tokio::time::timeout(std::time::Duration::from_secs(10), served)
            .await
            .expect("serve ends when the client stops reading")
            .unwrap();
        assert_eq!(end, ServeEnd::ClientNotReading);
        drop(lines);
    }

    #[test]
    fn serve_names_why_the_client_was_dropped() {
        use hotl_rpc::Closed;
        assert_eq!(serve_end(Some(Closed::InputClosed(None))), None);
        assert_eq!(
            serve_end(Some(Closed::WriteTimedOut(ACP_WRITE_TIMEOUT))),
            Some(ServeEnd::ClientNotReading)
        );
        assert_eq!(
            serve_end(Some(Closed::NotReading)),
            Some(ServeEnd::RepliesNotRead)
        );
    }

    #[hotl_test_macros::test]
    async fn every_reply_is_written_before_serve_returns_on_end_of_input() {
        use futures_util::FutureExt;
        use tokio::io::AsyncReadExt;
        let mut input = Vec::new();
        for id in 1..=400 {
            input.extend_from_slice(
                format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"nope\"}}\n").as_bytes(),
            );
        }
        let (mut client, server) = tokio::io::duplex(8 * 1024 * 1024);
        let end = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            serve(
                std::io::Cursor::new(input),
                server,
                factory(),
                info(),
                None,
                None,
            ),
        )
        .await
        .expect("serve ends when its input ends");
        assert_eq!(end, ServeEnd::InputClosed);
        let mut out = Vec::new();
        let mut buf = vec![0u8; 64 * 1024];
        while let Some(Ok(n)) = client.read(&mut buf).now_or_never() {
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        let replies = out.split(|b| *b == b'\n').filter(|l| !l.is_empty()).count();
        assert_eq!(replies, 400);
    }
}

mod caps_tests {
    use super::*;

    fn caps(meta: Value) -> ClientCaps {
        caps_of_initialize(&json!({
            "method": "initialize",
            "params": {"protocolVersion": 1, "clientCapabilities": {"_meta": meta}}
        }))
    }

    #[test]
    fn the_frames_only_key_is_read_from_initialize() {
        let asked = caps(json!({"hotl.dev/extensions": 1, "hotl.dev/frames": "only"}));
        assert!(asked.ext && asked.frames_only, "{asked:?}");
        assert!(!caps(json!({"hotl.dev/extensions": 1})).frames_only);
        assert!(!caps(json!({"hotl.dev/extensions": 1, "hotl.dev/frames": "all"})).frames_only);
        assert!(!caps(json!({"hotl.dev/extensions": 1, "hotl.dev/frames": true})).frames_only);
        assert!(!caps(json!({"hotl.dev/frames": "only"})).frames_only);
    }
}

mod no_key_tests {
    #[test]
    fn the_acp_no_key_message_does_not_mention_setup() {
        assert!(!super::NO_KEY_MESSAGE.contains("setup"));
        assert_eq!(
            super::NO_KEY_MESSAGE,
            "no API key — set ANTHROPIC_API_KEY (or HOTL_MODEL and that provider's key) in the \
             environment hotl starts from, then run `hotl doctor`"
        );
    }
}

pub(crate) mod serve_tests {
    use super::*;
    use hotl_engine::spawn_session;
    use hotl_store::{Masker, SessionLog};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    pub(crate) struct SlowSessionEnd(std::path::PathBuf);

    impl hotl_engine::hooks::Hooks for SlowSessionEnd {
        fn pre_tool<'a>(
            &'a self,
            _actor: &'a str,
            _name: &'a str,
            _input: &'a serde_json::Value,
        ) -> futures_util::future::BoxFuture<'a, hotl_engine::hooks::PreToolDecision> {
            Box::pin(async { hotl_engine::hooks::PreToolDecision::Continue })
        }
        fn post_tool<'a>(
            &'a self,
            _actor: &'a str,
            _name: &'a str,
            _result: &'a str,
            _truncated: bool,
        ) -> futures_util::future::BoxFuture<'a, Option<String>> {
            Box::pin(async { None })
        }
        fn on_session_end<'a>(
            &'a self,
            _actor: &'a str,
        ) -> futures_util::future::BoxFuture<'a, ()> {
            Box::pin(async move {
                tokio::time::sleep(std::time::Duration::from_millis(700)).await;
                std::fs::write(&self.0, "ended").unwrap();
            })
        }
    }

    pub(crate) fn slow_session_end(
        marker: &std::path::Path,
    ) -> std::sync::Arc<dyn hotl_engine::hooks::Hooks> {
        std::sync::Arc::new(SlowSessionEnd(marker.to_path_buf()))
    }

    fn info() -> ServerInfo {
        ServerInfo {
            skills: Vec::new(),
            workflows: Vec::new(),
            workflows_report: || json!({"runs": []}),
            default_mode: "ask".into(),
            default_plan: false,
            context_window: 200_000,
            stream_idle_secs: 90,
            model_resolver: None,
            key_available: true,
            sessions_dir: None,
            fallback_models: Vec::new(),
            model: "m".into(),
        }
    }

    fn hooked_factory(hooks: Arc<dyn hotl_engine::hooks::Hooks>) -> SessionFactory {
        Box::new(move |_spec| {
            let log = SessionLog::create_ephemeral("m", None, Masker::empty(), 0)
                .map_err(|e| e.to_string())?;
            let session_id = log.session_id.clone();
            let provider = Arc::new(hotl_provider::ScriptedProvider::new(vec![
                hotl_provider::ScriptedProvider::text_reply("done"),
            ]));
            Ok(SessionOpen {
                history: Vec::new(),
                memory_mode: None,
                worktree: None,
                lease: None,
                color: None,
                handle: {
                    let mut deps = hotl_testkit::session_deps(provider, log);
                    deps.system = "sys".into();
                    deps.hooks = Some(Arc::clone(&hooks));
                    spawn_session(deps)
                },
                name: None,
                mode: "ask".into(),
                plan: false,
                default_effort: None,
                effort_schedule: None,
                goal: None,
                todos: Vec::new(),
                effort: None,
                previous_model: None,
                session_id,
                warnings: Vec::new(),
                mcp_warnings: Vec::new(),
                title: None,
                model: None,
            })
        })
    }

    #[hotl_test_macros::test]
    async fn an_acp_client_that_disconnects_lets_session_end_finish() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ended");
        let factory = hooked_factory(slow_session_end(&marker));
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (sread, swrite) = tokio::io::split(server);
        let task = tokio::spawn(serve(sread, swrite, factory, info(), None, None));
        let (cread, mut cwrite) = tokio::io::split(client);
        let mut lines = BufReader::new(cread).lines();
        for msg in [
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}}),
            json!({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": std::env::temp_dir(), "mcpServers": []}}),
        ] {
            cwrite
                .write_all(format!("{msg}\n").as_bytes())
                .await
                .unwrap();
        }
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let line = lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("the server hung up");
                let msg: Value = serde_json::from_str(&line).unwrap();
                if msg["id"] == 2 {
                    assert!(msg.get("result").is_some(), "{msg}");
                    break;
                }
            }
        })
        .await
        .expect("the session opens");
        drop(cwrite);
        drop(lines);
        tokio::time::timeout(std::time::Duration::from_secs(30), task)
            .await
            .expect("the server returns once the client is gone")
            .unwrap();
        assert!(
            marker.exists(),
            "the session end hook finished before the server returned"
        );
    }
}

mod permissions_tests {
    use super::*;
    use hotl_provider::ScriptedProvider;
    use hotl_tools::rules::{AdminRules, Rules, SessionGrants};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    fn rules() -> Rules {
        let (mut rules, _) = Rules::from_sections(
            Some("[[allow]]\ntool = \"bash\"\nprefix = \"cargo \"\n"),
            Some("[[deny]]\ntool = \"bash\"\nprefix = \"git push\"\n"),
        )
        .unwrap();
        rules.merge_admin(
            AdminRules::from_toml("[[allow]]\ntool = \"bash\"\nprefix = \"make \"\n").unwrap(),
        );
        rules
    }

    fn grants() -> SessionGrants {
        let grants = SessionGrants::new(std::env::temp_dir());
        grants
            .add("bash", &json!({"command": "cargo test -p hotl-tui"}))
            .unwrap();
        grants
            .add("bash", &json!({"command": "cargo clippy"}))
            .unwrap();
        grants
    }

    fn hosts() -> Vec<(String, bool)> {
        vec![
            ("example.com".into(), false),
            ("registry.npmjs.org".into(), true),
        ]
    }

    #[test]
    fn the_permissions_report_lists_rules_grants_and_hosts() {
        let report = serde_json::to_value(permissions_report(
            "ask",
            true,
            &rules(),
            &grants(),
            hosts(),
        ))
        .unwrap();
        assert_eq!(
            report,
            json!({
                "type": "permissions_report",
                "mode": "ask",
                "plan": true,
                "rules": [
                    {"kind": "allow", "source": "admin", "text": "bash prefix \"make \""},
                    {"kind": "allow", "source": "user", "text": "bash prefix \"cargo \""},
                    {"kind": "deny", "source": "user", "text": "bash prefix \"git push\""},
                ],
                "grants": [
                    {"id": 1, "tool": "bash", "text": "cargo test -p hotl-tui"},
                    {"id": 2, "tool": "bash", "text": "cargo clippy"},
                ],
                "hosts": [
                    {"host": "example.com", "allowed": false},
                    {"host": "registry.npmjs.org", "allowed": true},
                ],
            })
        );
    }

    #[test]
    fn forget_removes_one_grant() {
        let grants = grants();
        let mut asked = Vec::new();
        let mut forget_host = |h: &str| {
            asked.push(h.to_string());
            false
        };
        let reply =
            serde_json::to_value(forget_permissions("1", &grants, &hosts(), &mut forget_host))
                .unwrap();
        assert_eq!(
            reply,
            json!({
                "type": "permissions_forgot",
                "target": "1",
                "grants": [{"id": 1, "tool": "bash", "text": "cargo test -p hotl-tui"}],
                "hosts": [],
            })
        );
        assert_eq!(grants.list().len(), 1);
        assert_eq!(grants.list()[0].id, 2);
        assert!(asked.is_empty());

        let mut table = hosts();
        let mut forget_host = |h: &str| {
            let before = table.len();
            table.retain(|(host, _)| host != h);
            table.len() != before
        };
        let reply = serde_json::to_value(forget_permissions(
            "Example.COM",
            &grants,
            &hosts(),
            &mut forget_host,
        ))
        .unwrap();
        assert_eq!(
            reply["hosts"],
            json!([{"host": "example.com", "allowed": false}])
        );
        assert_eq!(reply["grants"], json!([]));
        assert_eq!(table.len(), 1);

        let mut never = |_: &str| false;
        let reply =
            serde_json::to_value(forget_permissions("9", &grants, &hosts(), &mut never)).unwrap();
        assert_eq!(reply["grants"], json!([]));
        assert_eq!(reply["hosts"], json!([]));
        assert_eq!(grants.list().len(), 1);
    }

    #[test]
    fn forget_all_clears_grants_and_hosts() {
        let grants = grants();
        let mut table = hosts();
        let mut forget_host = |h: &str| {
            let before = table.len();
            table.retain(|(host, _)| host != h);
            table.len() != before
        };
        let reply = serde_json::to_value(forget_permissions(
            "all",
            &grants,
            &hosts(),
            &mut forget_host,
        ))
        .unwrap();
        assert_eq!(reply["grants"].as_array().map(Vec::len), Some(2), "{reply}");
        assert_eq!(
            reply["hosts"],
            json!([
                {"host": "example.com", "allowed": false},
                {"host": "registry.npmjs.org", "allowed": true},
            ])
        );
        assert!(grants.list().is_empty());
        assert!(table.is_empty());
    }

    fn info() -> ServerInfo {
        ServerInfo {
            skills: Vec::new(),
            workflows: Vec::new(),
            workflows_report: || json!({"runs": []}),
            default_mode: "ask".into(),
            default_plan: false,
            context_window: 200_000,
            stream_idle_secs: 90,
            model_resolver: None,
            key_available: true,
            sessions_dir: None,
            fallback_models: Vec::new(),
            model: "m".into(),
        }
    }

    fn factory() -> SessionFactory {
        Box::new(move |spec| {
            let name = match spec {
                SessionSpec::New { name, .. }
                | SessionSpec::Load { name, .. }
                | SessionSpec::Fork { name, .. } => name,
            };
            let log =
                hotl_store::SessionLog::create_ephemeral("m", None, hotl_store::Masker::empty(), 0)
                    .expect("log");
            let session_id = log.session_id.clone();
            let mut deps =
                hotl_testkit::session_deps(Arc::new(ScriptedProvider::new(Vec::new())), log);
            deps.cwd = std::env::temp_dir();
            deps.rules = Arc::new(rules());
            let handle = hotl_engine::spawn_session(deps);
            handle
                .session_grants()
                .add("bash", &json!({"command": "cargo test -p hotl-tui"}));
            Ok(SessionOpen {
                history: Vec::new(),
                memory_mode: None,
                worktree: None,
                lease: None,
                color: None,
                handle,
                name,
                mode: "ask".to_string(),
                plan: false,
                default_effort: None,
                effort_schedule: None,
                goal: None,
                todos: Vec::new(),
                effort: None,
                previous_model: None,
                session_id,
                warnings: Vec::new(),
                mcp_warnings: Vec::new(),
                title: None,
                model: None,
            })
        })
    }

    #[hotl_test_macros::test]
    async fn the_permissions_methods_answer_over_the_wire() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let (sread, swrite) = tokio::io::split(server);
        tokio::spawn(serve(sread, swrite, factory(), info(), None, None));
        let (cread, mut cwrite) = tokio::io::split(client);
        let mut lines = BufReader::new(cread).lines();
        let call = |id: u64, method: &str, params: Value| {
            let mut line =
                json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}).to_string();
            line.push('\n');
            line
        };
        let new = call(
            1,
            "session/new",
            json!({"cwd": std::env::temp_dir(), "mcpServers": []}),
        );
        let report = call(2, "_hotl/session/permissions", json!({}));
        let forget = call(
            3,
            "_hotl/session/permissions/forget",
            json!({"target": "1"}),
        );
        let bare = call(4, "_hotl/session/permissions/forget", json!({}));
        let mut answers = std::collections::HashMap::new();
        for line in [new, report, forget, bare] {
            cwrite.write_all(line.as_bytes()).await.unwrap();
            cwrite.flush().await.unwrap();
            let want = serde_json::from_str::<Value>(&line).unwrap()["id"].clone();
            let got = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                loop {
                    let line = lines.next_line().await.unwrap().unwrap();
                    let msg: Value = serde_json::from_str(&line).unwrap();
                    if msg["id"] == want && msg.get("method").is_none() {
                        break msg;
                    }
                }
            })
            .await
            .expect("an answer");
            answers.insert(want.as_u64().unwrap(), got);
        }
        let report = &answers[&2]["result"];
        assert_eq!(report["type"], "permissions_report");
        assert_eq!(report["mode"], "ask");
        assert_eq!(report["rules"].as_array().map(Vec::len), Some(3));
        assert_eq!(
            report["grants"],
            json!([{"id": 1, "tool": "bash", "text": "cargo test -p hotl-tui"}])
        );
        let forgot = &answers[&3]["result"];
        assert_eq!(forgot["type"], "permissions_forgot");
        assert_eq!(forgot["grants"].as_array().map(Vec::len), Some(1));
        assert_eq!(answers[&4]["error"]["code"], codes::INVALID_PARAMS);
    }
}

mod writer_tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[derive(Clone, Copy, Debug)]
    enum Kind {
        Plain,
        Stamped,
        Linked,
        LinkedThenStamped,
    }

    #[derive(Clone, Copy, Debug)]
    enum Change {
        Nothing,
        Reinitialized,
        NextClient,
        NextConnection,
    }

    async fn kept(kind: Kind, change: Change) -> bool {
        let (write, mut read) = tokio::io::duplex(1 << 16);
        let base = Writer::new(write);
        let derived = match kind {
            Kind::Plain => base.clone(),
            Kind::Stamped => base.stamped(),
            Kind::Linked => base.linked(),
            Kind::LinkedThenStamped => base.linked().stamped(),
        };
        match change {
            Change::Nothing => {}
            Change::Reinitialized => base.reinitialized(),
            Change::NextClient => base.next_client(false, || {}).await,
            Change::NextConnection => base.next_client(true, || {}).await,
        }
        send_line(&derived, b"probe\n".to_vec()).await;
        send_line(&base, b"end\n".to_vec()).await;
        base.drained(std::time::Duration::from_secs(10)).await;
        drop(derived);
        drop(base);
        let mut out = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            read.read_to_string(&mut out),
        )
        .await
        .expect("the writer closes")
        .unwrap();
        assert!(out.ends_with("end\n"), "{kind:?} {change:?}: {out:?}");
        out.contains("probe\n")
    }

    #[hotl_test_macros::test]
    async fn a_line_is_dropped_only_when_the_client_or_connection_it_was_written_for_has_changed() {
        use Change::*;
        use Kind::*;
        let table = [
            (Plain, Nothing, true),
            (Plain, Reinitialized, true),
            (Plain, NextClient, true),
            (Plain, NextConnection, true),
            (Stamped, Nothing, true),
            (Stamped, Reinitialized, false),
            (Stamped, NextClient, false),
            (Stamped, NextConnection, false),
            (Linked, Nothing, true),
            (Linked, Reinitialized, true),
            (Linked, NextClient, true),
            (Linked, NextConnection, false),
            (LinkedThenStamped, Nothing, true),
            (LinkedThenStamped, Reinitialized, false),
            (LinkedThenStamped, NextClient, false),
            (LinkedThenStamped, NextConnection, false),
        ];
        for (kind, change, want) in table {
            assert_eq!(kept(kind, change).await, want, "{kind:?} {change:?}");
        }
    }
}
