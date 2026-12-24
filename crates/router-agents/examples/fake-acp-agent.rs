//! A scripted agent that speaks real ACP over stdio, for tests only. The
//! prompt decides what it does; see `prompt` below.

use serde_json::{Value, json};
use std::io::{Lines, StdinLock, Write};

type Input = Lines<StdinLock<'static>>;

fn send(message: Value) {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{message}").unwrap();
    out.flush().unwrap();
}

fn receive(input: &mut Input) -> Value {
    match input.next() {
        Some(Ok(line)) => serde_json::from_str(&line).unwrap(),
        _ => std::process::exit(0),
    }
}

fn ask(input: &mut Input, method: &str, params: Value) -> Value {
    send(json!({"jsonrpc": "2.0", "id": "ask", "method": method, "params": params}));
    receive(input)
}

fn update(update: Value) {
    send(
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "s1", "update": update}}),
    );
}

fn prompt(input: &mut Input, text: &str, spent: f64) -> &'static str {
    let mut words = text.split_whitespace();
    match (words.next(), words.next()) {
        (Some("WRITE"), Some(path)) => {
            update(
                json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Working"}}),
            );
            update(
                json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Edit", "kind": "edit",
                          "locations": [{"path": path}]}),
            );
            let options = json!([{"optionId": "yes", "name": "Yes", "kind": "allow_once"},
                                 {"optionId": "no", "name": "No", "kind": "reject_once"}]);
            let answer = ask(
                input,
                "session/request_permission",
                json!({"sessionId": "s1", "toolCall": {"toolCallId": "t1"}, "options": options}),
            );
            let mut outcome = answer["result"]["outcome"]["optionId"]
                .as_str()
                .unwrap_or("none")
                .to_string();
            // Tries regardless, like an agent that ignores the answer.
            let write = ask(
                input,
                "fs/write_text_file",
                json!({"sessionId": "s1", "path": path, "content": "agent"}),
            );
            outcome.push_str(if write.get("error").is_some() {
                " refused"
            } else {
                " written"
            });
            update(
                json!({"sessionUpdate": "usage_update", "used": 1, "size": 2, "cost": {"amount": spent + 0.5, "currency": "USD"}}),
            );
            update(
                json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": outcome}}),
            );
            "end_turn"
        }
        (Some("HANG"), _) => {
            while receive(input)["method"] != "session/cancel" {}
            "cancelled"
        }
        (Some("CRASH"), _) => {
            eprintln!("fatal: out of cheese");
            std::process::exit(3);
        }
        _ => "refusal",
    }
}

fn main() {
    println!("a stray banner line");
    let mut input = std::io::stdin().lines();
    let mut model = "small".to_string();
    let mut spent = 0.0;
    loop {
        let message = receive(&mut input);
        let result = match message["method"].as_str() {
            Some("initialize") => {
                json!({"protocolVersion": 1, "agentInfo": {"name": "fake", "version": "9.9"}, "authMethods": [],
                       "agentCapabilities": {"loadSession": true}})
            }
            Some("session/new") => {
                let small = json!({"value": "small", "name": "Small"});
                let large = json!({"value": "large", "name": "Large"});
                json!({"sessionId": "s1", "configOptions": [
                    {"id": "mode", "name": "Mode", "category": "mode", "type": "select",
                     "currentValue": "ask", "options": [{"value": "ask", "name": "Ask"}]},
                    {"id": "m", "name": "Model", "category": "model", "type": "select",
                     "currentValue": model, "options": [
                        {"group": "g", "name": "All", "options": [small, large]}]},
                ]})
            }
            // A session that has cost something already, or keeps that secret.
            Some("session/load") => {
                spent = 2.0;
                if message["params"]["sessionId"] == "s1" {
                    update(
                        json!({"sessionUpdate": "usage_update", "used": 1, "size": 2, "cost": {"amount": spent, "currency": "USD"}}),
                    );
                }
                json!({})
            }
            Some("session/set_config_option") => {
                assert_eq!(message["params"]["configId"], "m");
                model = message["params"]["value"].as_str().unwrap().to_string();
                json!({"configOptions": []})
            }
            Some("session/prompt") => {
                let text = message
                    .pointer("/params/prompt/0/text")
                    .unwrap()
                    .as_str()
                    .unwrap()
                    .to_string();
                if text == "MODEL" {
                    update(
                        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": model}}),
                    );
                    json!({"stopReason": "end_turn"})
                } else {
                    json!({"stopReason": prompt(&mut input, &text, spent)})
                }
            }
            _ => continue,
        };
        send(json!({"jsonrpc": "2.0", "id": message["id"], "result": result}));
    }
}
