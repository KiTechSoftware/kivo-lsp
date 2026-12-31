use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct Client {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}
impl Client {
    fn new() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_kivo-lsp"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            input,
            output,
        }
    }
    fn send(&mut self, value: Value) {
        let bytes = serde_json::to_vec(&value).unwrap();
        write!(self.input, "Content-Length: {}\r\n\r\n", bytes.len()).unwrap();
        self.input.write_all(&bytes).unwrap();
        self.input.flush().unwrap();
    }
    fn receive(&mut self) -> Value {
        let mut length = None;
        loop {
            let mut line = String::new();
            assert!(
                self.output.read_line(&mut line).unwrap() > 0,
                "server closed"
            );
            if line == "\r\n" {
                break;
            }
            if let Some(n) = line.strip_prefix("Content-Length: ") {
                length = Some(n.trim().parse::<usize>().unwrap());
            }
        }
        let mut bytes = vec![0; length.unwrap()];
        self.output.read_exact(&mut bytes).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }
    fn request(&mut self, id: i32, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        let reply = self.receive();
        assert_eq!(reply["id"], id, "{reply}");
        reply
    }
    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc":"2.0","method":method,"params":params}));
    }
    fn open(&mut self, uri: &str, text: &str) -> Value {
        self.notify(
            "textDocument/didOpen",
            json!({"textDocument":{"uri":uri,"languageId":"kivo","version":1,"text":text}}),
        );
        self.receive()
    }
    fn stop(mut self) {
        assert!(self.request(99, "shutdown", Value::Null)["result"].is_null());
        self.notify("exit", Value::Null);
        assert!(self.child.wait().unwrap().success());
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}
fn pos(uri: &str, line: u32, character: u32) -> Value {
    json!({"textDocument":{"uri":uri},"position":{"line":line,"character":character}})
}

#[test]
fn editor_round_trip() {
    let mut c = Client::new();
    let init = c.request(1, "initialize", json!({}));
    assert_eq!(init["result"]["capabilities"]["positionEncoding"], "utf-16");
    c.notify("initialized", json!({}));
    let uri = "untitled:test.kivo";
    let text =
        "define port = 8080\r\nserver = {\r\n    title = \"😀\"\r\n    port = $port\r\n}\r\n";
    let diag = c.open(uri, text);
    assert_eq!(diag["params"]["diagnostics"], json!([]), "{diag}");
    let definition = c.request(2, "textDocument/definition", pos(uri, 3, 13));
    assert_eq!(
        definition["result"]["range"]["start"],
        json!({"line":0,"character":7}),
        "{definition}"
    );
    let hover = c.request(3, "textDocument/hover", pos(uri, 3, 13));
    assert!(hover["result"]["contents"]["value"]
        .as_str()
        .unwrap()
        .contains("port"));
    let mut refs = pos(uri, 3, 13);
    refs["context"] = json!({"includeDeclaration":true});
    let result = c.request(4, "textDocument/references", refs);
    assert_eq!(result["result"].as_array().unwrap().len(), 2, "{result}");
    let symbols = c.request(
        5,
        "textDocument/documentSymbol",
        json!({"textDocument":{"uri":uri}}),
    );
    assert!(symbols["result"].as_array().unwrap().len() >= 3);
    let format = c.request(
        6,
        "textDocument/formatting",
        json!({"textDocument":{"uri":uri},"options":{"tabSize":4,"insertSpaces":true}}),
    );
    assert!(format["result"].is_array(), "{format}");
    // UTF-16 columns 13 and 15 enclose the surrogate pair.
    c.notify("textDocument/didChange",json!({"textDocument":{"uri":uri,"version":2},"contentChanges":[{"range":{"start":{"line":2,"character":13},"end":{"line":2,"character":15}},"text":"x"}]}));
    let changed = c.receive();
    assert_eq!(changed["params"]["version"], 2);
    assert_eq!(changed["params"]["diagnostics"], json!([]), "{changed}");
    c.notify(
        "textDocument/didChange",
        json!({"textDocument":{"uri":uri,"version":3},"contentChanges":[{"text":"x = $missing"}]}),
    );
    let bad = c.receive();
    assert!(
        !bad["params"]["diagnostics"].as_array().unwrap().is_empty(),
        "{bad}"
    );
    c.notify("textDocument/didChange",json!({"textDocument":{"uri":uri,"version":4},"contentChanges":[{"text":"define port = 1\nx = $"}]}));
    let syntax = c.receive();
    assert!(!syntax["params"]["diagnostics"]
        .as_array()
        .unwrap()
        .is_empty());
    let completion = c.request(7, "textDocument/completion", pos(uri, 1, 5));
    assert!(
        completion["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["label"] == "port"),
        "{completion}"
    );
    c.notify("textDocument/didClose", json!({"textDocument":{"uri":uri}}));
    assert_eq!(c.receive()["params"]["diagnostics"], json!([]));
    assert_eq!(c.request(8, "unknown", json!({}))["error"]["code"], -32601);
    c.stop();
}

#[test]
fn formatting_modes() {
    for mode in ["Standard", "Inline", "Compact"] {
        let mut c = Client::new();
        c.request(
            1,
            "initialize",
            json!({"initializationOptions":{"formatMode":mode}}),
        );
        let uri = "untitled:format.kivo";
        c.open(uri, "server={host=\"localhost\",port=8080}");
        let result = c.request(
            2,
            "textDocument/formatting",
            json!({"textDocument":{"uri":uri},"options":{"tabSize":4,"insertSpaces":true}}),
        );
        let output = result["result"][0]["newText"].as_str().unwrap();
        match mode {
            "Standard" => assert!(output.contains("\n    host"), "{output}"),
            "Inline" => assert!(
                output.contains("host = \"localhost\", port = 8080"),
                "{output}"
            ),
            _ => assert!(output.contains("host=\"localhost\",port=8080"), "{output}"),
        }
        c.stop();
    }
}
#[test]
fn workspace_import_navigation_and_access() {
    let base = std::env::temp_dir().join(format!(
        "kivo-lsp-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let workspace = base.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let defaults = workspace.join("defaults.conf.kivo");
    let main = workspace.join("main.kivo");
    let private = base.join("private.kivo");
    std::fs::write(&defaults, "pub define port = 8080\ndefine secret = 1\n").unwrap();
    std::fs::write(&private, "pub define secret = 1\n").unwrap();
    std::fs::write(&main, "").unwrap();
    let uri = |path: &std::path::Path| url::Url::from_file_path(path).unwrap().to_string();
    let mut c = Client::new();
    c.request(
        1,
        "initialize",
        json!({"workspaceFolders":[{"uri":uri(&workspace),"name":"test"}]}),
    );
    let main_uri = uri(&main);
    let opened = c.open(
        &main_uri,
        "import { port } from \"defaults.conf\"\nserver = $port\n",
    );
    assert_eq!(opened["params"]["diagnostics"], json!([]), "{opened}");
    let definition = c.request(2, "textDocument/definition", pos(&main_uri, 1, 12));
    assert_eq!(
        definition["result"]["range"]["start"],
        json!({"line":0,"character":11}),
        "{definition}"
    );
    let destination = definition["result"]["uri"].as_str().unwrap();
    let completion = c.request(3, "textDocument/completion", pos(&main_uri, 1, 14));
    assert!(
        completion["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["label"] == "port"),
        "{completion}"
    );
    assert_eq!(
        url::Url::parse(destination)
            .unwrap()
            .to_file_path()
            .unwrap()
            .canonicalize()
            .unwrap(),
        defaults.canonicalize().unwrap()
    );
    c.notify("textDocument/didChange",json!({"textDocument":{"uri":main_uri,"version":2},"contentChanges":[{"text":"import { secret } from \"../private.kivo\"\nx = $secret"}]}));
    let denied = c.receive();
    assert!(
        !denied["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{denied}"
    );
    c.stop();
    std::fs::remove_dir_all(base).unwrap();
}
#[test]
fn unsaved_imports_refresh_diagnostics_and_navigation() {
    let root = std::env::temp_dir().join(format!(
        "kivo-lsp-overlay-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let defaults = root.join("defaults.conf.kivo");
    let main = root.join("main.kivo");
    std::fs::write(&defaults, "pub define port = 8080\n").unwrap();
    std::fs::write(&main, "").unwrap();
    let uri = |p: &std::path::Path| url::Url::from_file_path(p).unwrap().to_string();
    let mut c = Client::new();
    c.request(1, "initialize", json!({"rootUri":uri(&root)}));
    let main_uri = uri(&main);
    let defaults_uri = uri(&defaults);
    assert_eq!(
        c.open(
            &main_uri,
            "import { port } from \"defaults.conf\"\nport = $port"
        )["params"]["diagnostics"],
        json!([])
    );
    c.open(&defaults_uri, "\npub define port = 9000\n");
    let refreshed = c.receive();
    assert_eq!(refreshed["params"]["uri"], main_uri);
    let definition = c.request(2, "textDocument/definition", pos(&main_uri, 1, 9));
    assert_eq!(definition["result"]["uri"], defaults_uri);
    assert_eq!(
        definition["result"]["range"]["start"],
        json!({"line":1,"character":11})
    );
    let completion = c.request(3, "textDocument/completion", pos(&main_uri, 1, 9));
    assert!(
        completion["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["label"] == "port"),
        "{completion}"
    );
    c.notify("textDocument/didChange",json!({"textDocument":{"uri":defaults_uri,"version":2},"contentChanges":[{"text":"pub define other = 1"}]}));
    c.receive();
    let failed = c.receive();
    assert_eq!(failed["params"]["uri"], main_uri);
    assert!(
        !failed["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{failed}"
    );
    c.notify(
        "textDocument/didClose",
        json!({"textDocument":{"uri":defaults_uri}}),
    );
    c.receive();
    let restored = c.receive();
    assert_eq!(restored["params"]["diagnostics"], json!([]), "{restored}");
    c.stop();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn schema_diagnostics() {
    let mut c = Client::new();
    c.request(1, "initialize", json!({}));
    let bad = c.open(
        "untitled:schema.kivo",
        "schema {type = \"integer\"}\n\"wrong\"",
    );
    assert!(
        bad["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "KIVO_VALIDATION"),
        "{bad}"
    );
    c.stop();
}
#[test]
fn member_completion_and_invalid_utf16_edit() {
    let mut c = Client::new();
    c.request(1, "initialize", json!({}));
    let uri = "untitled:members.kivo";
    let text = "define server = (@version = 1) { nested = { host = \"😀\" } }\nx = $server.nested.";
    c.open(uri, text);
    let result = c.request(2, "textDocument/completion", pos(uri, 1, 19));
    assert!(
        result["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["label"] == "host"),
        "{result}"
    );
    c.notify(
        "textDocument/didChange",
        json!({"textDocument":{"uri":uri,"version":2},
        "contentChanges":[{"text":"x = \"😀\""}]}),
    );
    c.receive();
    c.notify("textDocument/didChange", json!({"textDocument":{"uri":uri,"version":3},
        "contentChanges":[{"range":{"start":{"line":0,"character":6},"end":{"line":0,"character":7}},"text":"x"}]}));
    let rejected = c.receive();
    assert_eq!(rejected["params"]["diagnostics"][0]["code"], "KIVO_SYNC");
    let result = c.request(
        3,
        "textDocument/formatting",
        json!({"textDocument":{"uri":uri}}),
    );
    assert_eq!(result["error"]["code"], -32602);
    c.notify(
        "textDocument/didChange",
        json!({"textDocument":{"uri":uri,"version":4},
        "contentChanges":[{"text":"x = \"😀\""}]}),
    );
    assert_eq!(c.receive()["params"]["diagnostics"], json!([]));
    c.stop();
}

#[test]
fn transport_recovers_from_invalid_json_and_requires_shutdown() {
    let mut c = Client::new();
    c.input.write_all(b"Content-Length: 1\r\n\r\n{").unwrap();
    c.input.flush().unwrap();
    assert_eq!(c.receive()["error"]["code"], -32700);
    assert!(c.request(1, "initialize", json!({}))["result"].is_object());
    c.notify("exit", Value::Null);
    assert!(!c.child.wait().unwrap().success());
}
#[test]
fn configured_limits_and_incremental_recovery() {
    let mut c = Client::new();
    let invalid = c.request(
        1,
        "initialize",
        json!({"initializationOptions":{"limits":{"sourceBytes":0}}}),
    );
    assert_eq!(invalid["error"]["code"], -32602);
    let invalid = c.request(
        2,
        "initialize",
        json!({"initializationOptions":{"limits":{"unknown":1}}}),
    );
    assert_eq!(invalid["error"]["code"], -32602);
    let init = c.request(
        3,
        "initialize",
        json!({"initializationOptions":{"limits":{"sourceBytes":2097152}}}),
    );
    assert!(init["result"].is_object());
    let uri = "untitled:configured.kivo";
    let source = format!("x = \"{}\"", "a".repeat((1 << 20) + 10));
    assert_eq!(c.open(uri, &source)["params"]["diagnostics"], json!([]));
    let too_large = "a".repeat((2 << 20) + 1);
    c.notify(
        "textDocument/didChange",
        json!({"textDocument":{"uri":uri,"version":2},
        "contentChanges":[{"text":too_large}]}),
    );
    assert_eq!(c.receive()["params"]["diagnostics"][0]["code"], "KIVO_SYNC");
    c.notify(
        "textDocument/didChange",
        json!({"textDocument":{"uri":uri,"version":3},
        "contentChanges":[{"range":{"start":{"line":0,"character":0},
        "end":{"line":0,"character":2097153}},"text":"x = 1"}]}),
    );
    assert_eq!(c.receive()["params"]["diagnostics"], json!([]));
    c.stop();
}

#[test]
fn invalid_positions_and_size_limits_require_full_resync() {
    let mut c = Client::new();
    c.request(1, "initialize", json!({}));
    let uri = "untitled:limits.kivo";
    c.open(uri, "x = 1\n");
    let mut version = 1;
    for (line, character) in [(0, 100), (3, 0)] {
        version += 1;
        c.notify(
            "textDocument/didChange",
            json!({"textDocument":{"uri":uri,"version":version},
            "contentChanges":[{"range":{"start":{"line":line,"character":character},
            "end":{"line":line,"character":character}},"text":"oops"}]}),
        );
        assert_eq!(c.receive()["params"]["diagnostics"][0]["code"], "KIVO_SYNC");
        version += 1;
        c.notify(
            "textDocument/didChange",
            json!({"textDocument":{"uri":uri,"version":version},
            "contentChanges":[{"text":"x = 1\n"}]}),
        );
        assert_eq!(c.receive()["params"]["diagnostics"], json!([]));
    }
    version += 1;
    c.notify(
        "textDocument/didChange",
        json!({"textDocument":{"uri":uri,"version":version},
        "contentChanges":[{"text":"x".repeat((1 << 20) + 1)}]}),
    );
    assert_eq!(c.receive()["params"]["diagnostics"][0]["code"], "KIVO_SYNC");
    let too_large = c.open("untitled:large.kivo", &"x".repeat((1 << 20) + 1));
    assert_eq!(too_large["params"]["diagnostics"][0]["code"], "KIVO_SYNC");
    c.stop();
}

#[test]
fn transitive_unsaved_imports_and_denied_paths() {
    let root = std::env::temp_dir().join(format!(
        "kivo-lsp-new-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    let workspace = root.join("workspace");
    let uri = |p: &std::path::Path| url::Url::from_file_path(p).unwrap().to_string();
    let a = uri(&workspace.join("a.kivo"));
    let b = uri(&workspace.join("b.kivo"));
    let d = uri(&workspace.join("c.kivo"));
    let mut c = Client::new();
    c.request(1, "initialize", json!({"rootUri":uri(&workspace)}));
    assert!(
        !c.open(&a, "import { value } from \"b\"\nx = $value")["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    c.open(&b, "pub import { value } from \"c\"");
    c.receive(); // a depends on b
    c.open(&d, "pub define value = 1");
    // Both a and b must be refreshed, even if a previously failed to resolve b.
    let first = c.receive();
    let second = c.receive();
    let mut refreshed = vec![
        first["params"]["uri"].as_str().unwrap(),
        second["params"]["uri"].as_str().unwrap(),
    ];
    refreshed.sort();
    let mut expected = vec![a.as_str(), b.as_str()];
    expected.sort();
    assert_eq!(refreshed, expected);
    assert_eq!(first["params"]["diagnostics"], json!([]));
    assert_eq!(second["params"]["diagnostics"], json!([]));
    let definition = c.request(2, "textDocument/definition", pos(&a, 1, 7));
    assert_eq!(definition["result"]["uri"], d, "{definition}");
    c.notify(
        "textDocument/didChange",
        json!({"textDocument":{"uri":d,"version":2},
        "contentChanges":[{"text":"pub define different = 1"}]}),
    );
    c.receive();
    let first = c.receive();
    let second = c.receive();
    for message in [first, second] {
        assert!(!message["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty());
    }
    let outside = uri(&root.join("outside.kivo"));
    c.open(&outside, "pub define secret = 1");
    c.notify(
        "textDocument/didChange",
        json!({"textDocument":{"uri":a,"version":2},
        "contentChanges":[{"text":"import { secret } from \"../outside.kivo\"\nx = $secret"}]}),
    );
    assert!(!c.receive()["params"]["diagnostics"]
        .as_array()
        .unwrap()
        .is_empty());
    c.stop();
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn completion_recovers_in_incomplete_documents() {
    let mut c = Client::new();
    c.request(1, "initialize", json!({}));
    for (i, text) in [
        "define port = 1\nserver = {\n  value = $po",
        "define port = 1\nimport { po",
        "define port = 1\nx (@id = $po",
        "define port = 1\nbroken = ???\nx = $po",
    ]
    .iter()
    .enumerate()
    {
        let uri = format!("untitled:recovery-{i}.kivo");
        c.open(&uri, text);
        let line = text.lines().count() as u32 - 1;
        let character = text.lines().last().unwrap().encode_utf16().count() as u32;
        let reply = c.request(
            10 + i as i32,
            "textDocument/completion",
            pos(&uri, line, character),
        );
        assert!(
            reply["result"]["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["label"] == "port"),
            "{text}: {reply}"
        );
    }
    c.stop();
}
