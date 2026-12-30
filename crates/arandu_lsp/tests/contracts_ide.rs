//! Stdio E2E tests for contract IDE integration (Wave 3 Slice D3):
//! hover contracts, signatureHelp contracts, and contextual semantic tokens
//! (`requires`/`ensures`/`ghost` keywords vs `let requires = 1` variable).
#![allow(clippy::expect_used, clippy::unwrap_used)]

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn write_msg(stdin: &mut impl Write, msg: &Value) {
    let body = serde_json::to_vec(msg).unwrap();
    write!(stdin, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
    stdin.write_all(&body).unwrap();
    stdin.flush().unwrap();
}

fn read_msg(reader: &mut impl BufRead) -> Option<Value> {
    let mut content_length = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
            content_length = rest.trim().parse::<usize>().ok();
        }
    }
    let len = content_length?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).ok()?;
    serde_json::from_slice(&buf).ok()
}

fn wait_for_id(rx: &mpsc::Receiver<Value>, id: i64) -> Value {
    loop {
        let msg = rx
            .recv_timeout(Duration::from_secs(30))
            .expect("timed out waiting for LSP response");
        if msg.get("id").and_then(Value::as_i64) == Some(id) {
            return msg;
        }
    }
}

fn decode_semantic_tokens(data: &[u64]) -> Vec<(u32, u32, u32, u32)> {
    let mut line = 0u32;
    let mut col = 0u32;
    let mut out = Vec::new();
    for chunk in data.as_chunks::<5>().0 {
        let dl = chunk[0] as u32;
        let dc = chunk[1] as u32;
        let len = chunk[2] as u32;
        let token_type = chunk[3] as u32;
        line += dl;
        col = if dl == 0 { col + dc } else { dc };
        out.push((line, col, len, token_type));
    }
    out
}

#[test]
fn hover_signature_help_and_semantic_tokens_handle_contracts_and_ghost() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_arandu-lsp"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn arandu-lsp");
    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        while let Some(msg) = read_msg(&mut reader) {
            if tx.send(msg).is_err() {
                break;
            }
        }
    });

    write_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "processId": null,
                "rootUri": null,
                "capabilities": {}
            }
        }),
    );
    let _init = wait_for_id(&rx, 1);
    write_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "initialized",
            "params": {}
        }),
    );

    let uri = "file:///contracts_ide_test.aru";
    let source = "\
/// Clamps a value.
func clamp(x: int): int
    requires x >= 0
    ensures result >= x
{
    ghost let snap = x
    let requires = 1
    return x + requires
}

func caller(): int {
    return clamp(5)
}
";
    write_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "arandu",
                    "version": 1,
                    "text": source
                }
            }
        }),
    );

    // 1. Hover on `clamp` call (line 11, col 12)
    write_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "textDocument/hover",
            "params": {
                "textDocument": { "uri": uri },
                "position": { "line": 11, "character": 12 }
            }
        }),
    );
    let hover = wait_for_id(&rx, 2);
    let hover_text = hover["result"]["contents"]["value"]
        .as_str()
        .expect("hover markdown");
    assert!(
        hover_text.contains("requires x >= 0") && hover_text.contains("ensures result >= x"),
        "expected contracts in hover:\n{hover_text}"
    );
    assert!(
        hover_text.contains("Clamps a value."),
        "expected doc comment in hover:\n{hover_text}"
    );

    // 2. SignatureHelp inside `clamp(5)` (line 11, col 17)
    write_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "textDocument/signatureHelp",
            "params": {
                "textDocument": { "uri": uri },
                "position": { "line": 11, "character": 17 }
            }
        }),
    );
    let sig_help = wait_for_id(&rx, 3);
    let sig_doc = sig_help["result"]["signatures"][0]["documentation"]["value"]
        .as_str()
        .expect("signatureHelp documentation");
    assert!(
        sig_doc.contains("requires x >= 0") && sig_doc.contains("ensures result >= x"),
        "expected contracts in signatureHelp:\n{sig_doc}"
    );

    // 3. Semantic tokens: contract `requires` (line 2, col 4), `ensures` (line 3, col 4),
    //    `ghost` (line 5, col 4) must be Keyword (0); `let requires = 1` (line 6, col 8)
    //    must be Variable (2).
    write_msg(
        &mut stdin,
        &json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "textDocument/semanticTokens/full",
            "params": {
                "textDocument": { "uri": uri }
            }
        }),
    );
    let sem = wait_for_id(&rx, 4);
    let raw: Vec<u64> = sem["result"]["data"]
        .as_array()
        .expect("semantic tokens data")
        .iter()
        .map(|v| v.as_u64().unwrap())
        .collect();
    let decoded = decode_semantic_tokens(&raw);

    let find_tok = |line: u32, col: u32| {
        decoded
            .iter()
            .find(|(l, c, _, _)| *l == line && *c == col)
            .map(|(_, _, _, ty)| *ty)
    };
    assert_eq!(
        find_tok(2, 4),
        Some(0),
        "contract `requires` must be Keyword"
    );
    assert_eq!(
        find_tok(3, 4),
        Some(0),
        "contract `ensures` must be Keyword"
    );
    assert_eq!(
        find_tok(5, 4),
        Some(0),
        "`ghost` in `ghost let` must be Keyword"
    );
    assert_eq!(
        find_tok(6, 8),
        Some(2),
        "`let requires = 1` must remain Variable"
    );

    // Shutdown cleanly.
    write_msg(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "id": 5, "method": "shutdown", "params": null }),
    );
    let _ = wait_for_id(&rx, 5);
    write_msg(
        &mut stdin,
        &json!({ "jsonrpc": "2.0", "method": "exit", "params": null }),
    );
    drop(stdin);
    let status = child.wait().expect("wait arandu-lsp");
    assert!(status.success(), "arandu-lsp exited with {status}");
}
