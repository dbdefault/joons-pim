use serde_json::{Value as V, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Command, Stdio},
    thread,
};

fn server() -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_joons-pim"));
    for k in [
        "NOTION_API_KEY",
        "NOTION_TOKEN_FILE",
        "KEEP_BRIDGE_CMD",
        "ASIDE_BIN",
        "GWS_BIN",
    ] {
        c.env_remove(k);
    }
    c.env("NO_PROXY", "*")
        .env("no_proxy", "*")
        .env("GWS_BIN", "missing-pim-cli")
        .env("ASIDE_BIN", "missing-pim-cli");
    c
}

fn send(c: &mut Command, requests: &[V]) -> Vec<V> {
    let mut child = c
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for req in requests {
        writeln!(stdin, "{req}").unwrap();
    }
    drop(stdin);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success() && out.stderr.is_empty());
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(!text.contains("private-diagnostic"));
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn call(name: &str, args: V) -> V {
    json!({"jsonrpc":"2.0","id":"call","method":"tools/call","params":{"name":name,"arguments":args}})
}
fn results(c: &mut Command, requests: &[V]) -> Vec<V> {
    let replies = send(c, requests);
    assert_eq!(replies.len(), requests.len());
    replies
        .into_iter()
        .map(|r| {
            assert_eq!(r["id"], "call");
            let body = &r["result"]["structuredContent"];
            assert_eq!(r["result"]["isError"], body["ok"] == false);
            assert_eq!(r["result"]["content"][0]["text"], body.to_string());
            if body["ok"] == false {
                assert!(body["message"].is_string());
                body["error_code"].clone()
            } else {
                body["data"].clone()
            }
        })
        .collect()
}

#[test]
fn handshake_and_approval_annotations() {
    let r = send(
        &mut server(),
        &[
            json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        ],
    );
    assert_eq!(r.len(), 2);
    assert_eq!(r[0]["result"]["serverInfo"]["name"], "joons-pim");
    assert_eq!(r[0]["result"]["protocolVersion"], "2025-03-26");
    let tools = r[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 16);
    for t in tools {
        let write = matches!(
            t["name"].as_str().unwrap().split_once('.').unwrap().1,
            "create" | "update" | "complete" | "delete"
        );
        assert_eq!(t["inputSchema"]["additionalProperties"], false);
        assert_eq!(t["annotations"]["readOnlyHint"], !write);
        assert_eq!(t["annotations"]["destructiveHint"], write);
        assert_eq!(t["annotations"]["idempotentHint"], !write);
        assert_eq!(t["annotations"]["openWorldHint"], true);
    }
    let tool = |name: &str| tools.iter().find(|t| t["name"] == name).unwrap();
    let create = tool("notion.create")["description"].as_str().unwrap();
    assert!(create.contains("parent_id") && create.contains("optional"));
    assert!(!create.contains("REST requires"));
    let search = tool("notion.search");
    assert_eq!(search["inputSchema"]["properties"]["limit"]["maximum"], 10);
    assert!(search["description"].as_str().unwrap().contains("10"));
    let props = &tool("notion.read")["inputSchema"]["properties"];
    assert!(props.get("id").is_some() && props.get("page_id").is_some());
}

#[test]
fn notion_read_accepts_uppercase_uuid_url_and_page_id_alias() {
    let id = "123456789abcdef0123456789abcdef0";
    let upper = id.to_ascii_uppercase();
    let (url, worker) = http(vec![
        (200, r#"{"id":"page"}"#),
        (200, r#"{"results":[]}"#),
        (200, r#"{"id":"page"}"#),
        (200, r#"{"results":[]}"#),
    ]);
    let mut c = server();
    c.env("NOTION_API_BASE", url)
        .env("NOTION_API_KEY", "private-diagnostic");
    let r = results(
        &mut c,
        &[
            call("notion.read", json!({"page_id":upper})),
            call(
                "notion.read",
                json!({"id":format!("https://www.notion.so/Example-{upper}?v=view")}),
            ),
        ],
    );
    for read in &r {
        assert_eq!(read["page"]["id"], "page");
        assert_eq!(read["children"]["results"], json!([]));
    }
    let req = worker.join().unwrap();
    assert_eq!(
        req.iter()
            .map(|(path, _)| path.as_str())
            .collect::<Vec<_>>(),
        [
            format!("GET /v1/pages/{id} HTTP/1.1"),
            format!("GET /v1/blocks/{id}/children HTTP/1.1"),
            format!("GET /v1/pages/{id} HTTP/1.1"),
            format!("GET /v1/blocks/{id}/children HTTP/1.1"),
        ]
    );
}

#[test]
fn invalid_arguments_name_field_and_constraint() {
    let replies = send(
        &mut server(),
        &[
            call("notion.search", json!({"query":"x","limit":11})),
            call("notion.read", json!({})),
            call("notion.read", json!({"page_id":"../users"})),
        ],
    );
    let messages: Vec<_> = replies
        .iter()
        .map(|reply| {
            let body = &reply["result"]["structuredContent"];
            assert_eq!(body["error_code"], "INVALID_ARGUMENTS");
            body["message"].as_str().unwrap()
        })
        .collect();
    assert!(messages[0].contains("limit") && messages[0].contains("1..=10"));
    assert!(messages[1].contains("id") && messages[1].contains("page_id"));
    assert!(messages[2].contains("page_id"));
}

#[test]
fn invalid_arguments_do_not_reach_providers() {
    let r = results(
        &mut server(),
        &[
            call("tasks.lists", json!({"unknown":true})),
            call("tasks.create", json!({"title":" "})),
            call(
                "tasks.create",
                json!({"title":"ok","due":"2026-02-30T00:00:00Z"}),
            ),
            call("tasks.complete", json!({"task_id":"a","completed":0})),
            call("tasks.list", json!({"show_completed":"true"})),
            call("keep.search", json!({"query":"x","limit":0})),
            call("tasks.search", json!({"query":"x","limit":101})),
            call("notion.search", json!({"query":"x","limit":11})),
            call("notion.read", json!({})),
            call("keep.list", V::Null),
            call("tasks.update", json!({"task_id":"t"})),
            call("tasks.update", json!({"task_id":"t","status":"done"})),
            call("tasks.update", json!({"task_id":"t","title":""})),
            call("tasks.delete", json!({"task_id":" "})),
            call("keep.create", json!({"text":""})),
            call("keep.update", json!({"query":"q"})),
            call("keep.update", json!({"query":"","append":"x"})),
            call("notion.create", json!({"title":"t","parent_id":""})),
            call("notion.create", json!({"title":" "})),
            call("notion.update", json!({"page_id":"p","mode":"append"})),
            call(
                "notion.update",
                json!({"page_id":"p","mode":"add","content":"x"}),
            ),
            call("notion.delete", json!({"page_id":"../users"})),
            call("notion.delete", json!({})),
        ],
    );
    assert_eq!(r[0], "UNKNOWN_ARGUMENTS");
    assert!(r[1..].iter().all(|v| v == "INVALID_ARGUMENTS"));
}

#[test]
fn no_credentials_or_executable() {
    let r = results(
        &mut server(),
        &[
            call("keep.list", json!({})),
            call("notion.read", json!({"id":"p"})),
        ],
    );
    assert_eq!(r[0], "EXECUTABLE_NOT_FOUND");
    assert_eq!(r[1], "NOTION_AUTH_REQUIRED");
}

struct Temp(PathBuf);
impl Temp {
    fn new(label: &str) -> Self {
        let p = std::env::temp_dir().join(format!("joons-pim-{}-{label}", std::process::id()));
        fs::create_dir(&p).unwrap();
        Self(p)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn cli_commands_and_auth_errors() {
    let tmp = Temp::new("cli");
    let bin = tmp.0.join(format!("mock{}", std::env::consts::EXE_SUFFIX));
    assert!(
        Command::new("rustc")
            .args(["--edition=2024", "tests/support/cli.rs", "-o"])
            .arg(&bin)
            .status()
            .unwrap()
            .success()
    );
    let mut c = server();
    c.env("GWS_BIN", &bin).env("ASIDE_BIN", &bin);
    let r = results(
        &mut c,
        &[
            call("tasks.lists", json!({})),
            call("tasks.list", json!({})),
            call("tasks.search", json!({"query":"abc"})),
            call(
                "tasks.create",
                json!({"title":"a \"b\" & c","notes":"n","due":"2026-12-01T12:00:00Z"}),
            ),
            call("tasks.complete", json!({"task_id":"t"})),
            call(
                "tasks.complete",
                json!({"tasklist_id":"l","task_id":"t","completed":false}),
            ),
            call("keep.list", json!({"limit":1})),
            call("keep.search", json!({"query":"second"})),
        ],
    );
    assert_eq!(r[0]["resource"], "tasklists");
    assert_eq!(r[0]["params"], json!({"maxResults":50}));
    assert_eq!(
        r[1]["params"],
        json!({"tasklist":"@default","maxResults":50,"showCompleted":false})
    );
    assert_eq!(r[2]["items"], json!([{"notes":"aBc"},{"title":"ABC"}]));
    assert_eq!(r[3]["action"], "insert");
    assert_eq!(
        r[3]["body"],
        json!({"title":"a \"b\" & c","notes":"n","due":"2026-12-01T12:00:00Z"})
    );
    assert_eq!(r[4]["action"], "patch");
    assert_eq!(r[4]["body"]["status"], "completed");
    assert_eq!(r[5]["params"], json!({"tasklist":"l","task":"t"}));
    assert_eq!(r[5]["body"]["status"], "needsAction");
    assert_eq!(r[6]["items"], json!([{"text":"first"}]));
    assert_eq!(r[7]["items"], json!([{"title":"SECOND"}]));
    let note = json!({"title":"제목 \"test\"","text":"'); alert(1); //\n${x}`"});
    let edit = json!({"query":"TEST","title":"","text":"body","append":"!"});
    let r = results(
        &mut c,
        &[
            call(
                "tasks.update",
                json!({"tasklist_id":"l","task_id":"t","notes":"","due":"2026-12-02T00:00:00Z","status":"needsAction","title":"new"}),
            ),
            call("tasks.delete", json!({"task_id":"t"})),
            call("keep.create", note.clone()),
            call("keep.update", edit.clone()),
        ],
    );
    assert_eq!(r[0]["action"], "patch");
    assert_eq!(r[0]["params"], json!({"tasklist":"l","task":"t"}));
    assert_eq!(
        r[0]["body"],
        json!({"notes":"","due":"2026-12-02T00:00:00Z","status":"needsAction","title":"new"})
    );
    assert_eq!(
        r[1],
        json!({"deleted":true,"task_id":"t","tasklist_id":"@default"})
    );
    assert_eq!(r[2]["input"], note);
    assert_eq!(r[3]["input"], edit);
    for (response, code) in [
        (
            r#"{"url":"https://keep.google.com/","error_code":"NOT_FOUND"}"#,
            "NOT_FOUND",
        ),
        (
            r#"{"url":"https://keep.google.com.invalid/"}"#,
            "KEEP_AUTH_REQUIRED",
        ),
    ] {
        c.env("KEEP_BRIDGE_CMD", &bin).env("MOCK_KEEP", response);
        assert_eq!(
            results(&mut c, &[call("keep.update", edit.clone())])[0],
            code
        );
    }
    c.env("KEEP_BRIDGE_CMD", &bin)
        .env("MOCK_ERROR", "https://accounts.google.com/login");
    assert_eq!(
        results(&mut c, &[call("keep.list", json!({}))])[0],
        "KEEP_AUTH_REQUIRED"
    );
    for err in ["401", "authError", "invalid_grant", "No credentials"] {
        c.env("MOCK_ERROR", err);
        assert_eq!(
            results(&mut c, &[call("tasks.lists", json!({}))])[0],
            "GWS_AUTH_REQUIRED"
        );
    }
}

type Requests = thread::JoinHandle<Vec<(String, V)>>;
fn http(responses: Vec<(u16, &'static str)>) -> (String, Requests) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let worker = thread::spawn(move || {
        let mut requests = Vec::new();
        for (status, response) in responses {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&stream);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert!(reader.read_line(&mut headers).unwrap() > 0);
            }
            let len = headers
                .lines()
                .find_map(|s| s.strip_prefix("Content-Length: "))
                .map_or(0, |s| s.parse().unwrap());
            let mut buf = vec![0; len];
            reader.read_exact(&mut buf).unwrap();
            let body = if len > 0 {
                serde_json::from_slice(&buf).unwrap()
            } else {
                V::Null
            };
            assert!(headers.contains("Authorization: Bearer private-diagnostic\r\n"));
            let path = headers.lines().next().unwrap().to_owned();
            if path.contains("/v1/") {
                assert!(headers.contains("Notion-Version: 2022-06-28"));
            } else if body["method"] != "initialize" {
                assert!(headers.contains("Mcp-Session-Id: mock-session"));
            }
            requests.push((path, body));
            let kind = if response.starts_with("event:") {
                "text/event-stream"
            } else {
                "application/json"
            };
            write!(stream,"HTTP/1.1 {status} Mock\r\nConnection: close\r\nContent-Type: {kind}\r\nMcp-Session-Id: mock-session\r\nContent-Length: {}\r\n\r\n{response}",response.len()).unwrap();
        }
        requests
    });
    (url, worker)
}

#[test]
fn rest_search_page_database_and_auth() {
    let (url, worker) = http(vec![
        (
            200,
            r#"{"results":[{"id":"p","title":"private-diagnostic"},{"id":"q"}]}"#,
        ),
        (200, r#"{"id":"p"}"#),
        (200, r#"{"results":[{"id":"block"}]}"#),
        (404, "{}"),
        (200, r#"{"results":[{"id":"row"}]}"#),
        (401, "private-diagnostic"),
    ]);
    let mut c = server();
    c.env("NOTION_API_BASE", url)
        .env("NOTION_API_KEY", "private-diagnostic")
        .env("NOTION_TOKEN_FILE", "nonexistent");
    let r = results(
        &mut c,
        &[
            call("notion.search", json!({"query":"a \"b\"","limit":1})),
            call("notion.read", json!({"id":"p"})),
            call("notion.read", json!({"id":"db"})),
            call("notion.search", json!({"query":"denied"})),
        ],
    );
    assert_eq!(
        r[0]["results"],
        json!([{"id":"p","title":"[redacted]","exact_match":false}])
    );
    assert_eq!(r[1]["children"]["results"][0]["id"], "block");
    assert_eq!(r[2]["results"][0]["id"], "row");
    assert_eq!(r[3], "NOTION_AUTH_REQUIRED");
    let req = worker.join().unwrap();
    assert_eq!(
        req[0],
        (
            "POST /v1/search HTTP/1.1".into(),
            json!({"query":"a \"b\"","page_size":1})
        )
    );
    assert!(req[1].0.starts_with("GET /v1/pages/p "));
    assert!(req[2].0.starts_with("GET /v1/blocks/p/children "));
    assert!(req[4].0.starts_with("POST /v1/databases/db/query "));
}

#[test]
fn rest_page_writes() {
    let (url, worker) = http(vec![
        (201, r#"{"id":"p"}"#),
        (200, r#"{"results":[{"id":"old"}]}"#),
        (200, "{}"),
        (200, "{}"),
        (200, "{}"),
        (200, "{}"),
        (200, "{}"),
    ]);
    let mut c = server();
    c.env("NOTION_API_BASE", url)
        .env("NOTION_API_KEY", "private-diagnostic");
    let r = results(
        &mut c,
        &[
            call("notion.create", json!({"title":"missing parent"})),
            call(
                "notion.create",
                json!({"title":"A","parent_id":"https://notion.so/root","content":"one"}),
            ),
            call(
                "notion.update",
                json!({"page_id":"p","title":"B","content":"two"}),
            ),
            call(
                "notion.update",
                json!({"page_id":"p","content":"three","mode":"append"}),
            ),
            call("notion.delete", json!({"page_id":"p"})),
        ],
    );
    assert_eq!(r[0], "INVALID_ARGUMENTS");
    assert_eq!(r[1]["id"], "p");
    assert!(r[2..].iter().all(V::is_object));
    let req = worker.join().unwrap();
    assert_eq!(req[0].0, "POST /v1/pages HTTP/1.1");
    assert_eq!(req[0].1["parent"]["page_id"], "root");
    assert_eq!(
        req[0].1["properties"]["title"]["title"][0]["text"]["content"],
        "A"
    );
    assert_eq!(req[1].0, "GET /v1/blocks/p/children HTTP/1.1");
    assert_eq!(req[2].0, "PATCH /v1/pages/p HTTP/1.1");
    assert_eq!(
        req[2].1["properties"]["title"]["title"][0]["text"]["content"],
        "B"
    );
    assert_eq!(req[3].0, "PATCH /v1/blocks/p/children HTTP/1.1");
    assert_eq!(
        req[4],
        (
            "PATCH /v1/blocks/old HTTP/1.1".into(),
            json!({"archived":true})
        )
    );
    assert_eq!(req[5].0, req[3].0);
    for (i, text) in [(0, "one"), (3, "two"), (5, "three")] {
        assert_eq!(
            req[i].1["children"][0]["paragraph"]["rich_text"][0]["text"]["content"],
            text
        );
    }
    assert_eq!(
        req[6],
        (
            "PATCH /v1/pages/p HTTP/1.1".into(),
            json!({"archived":true})
        )
    );
}

#[test]
fn oauth_mcp_json_and_event_stream() {
    let tmp = Temp::new("oauth");
    let path = tmp.0.join("mock.json");
    fs::write(&path, r#"{"access_token":"private-diagnostic"}"#).unwrap();
    let init = (
        200,
        r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18"}}"#,
    );
    let ok = (
        200,
        r#"{"id":2,"result":{"structuredContent":{"ok":true}}}"#,
    );
    let (url, worker) = http(vec![
        init,
        (202, ""),
        (
            200,
            "event: message\ndata: {\"id\":2,\"result\":{\"structuredContent\":{\"results\":[{\"title\":\"Food\"},{\"highlight\":\"a FOO\"},{\"url\":\"/Foo\"},{\"title\":\"bar\"},2]}}}\n\n",
        ),
        init,
        (202, ""),
        (
            200,
            r#"{"id":2,"result":{"content":[{"type":"text","text":"page"}]}}"#,
        ),
        init,
        (202, ""),
        ok,
        init,
        (202, ""),
        ok,
        (
            200,
            r#"{"id":3,"result":{"structuredContent":{"ok":true}}}"#,
        ),
        init,
        (202, ""),
        ok,
        init,
        (202, ""),
        ok,
    ]);
    let mut c = server();
    c.env("NOTION_MCP_URL", format!("{url}/mcp"))
        .env("NOTION_TOKEN_FILE", path);
    let r = results(
        &mut c,
        &[
            call("notion.search", json!({"query":"foo","limit":4})),
            call("notion.read", json!({"id":"p"})),
            call(
                "notion.create",
                json!({"title":"A","content":"# One","parent_id":"root"}),
            ),
            call(
                "notion.update",
                json!({"page_id":"p","title":"B","content":"two"}),
            ),
            call(
                "notion.update",
                json!({"page_id":"p","mode":"append","content":"three"}),
            ),
            call("notion.delete", json!({"page_id":"p"})),
        ],
    );
    assert_eq!(
        r[0]["results"],
        json!([
            {"title":"Food","exact_match":true},{"highlight":"a FOO","exact_match":true},
            {"url":"/Foo","exact_match":true},{"title":"bar","exact_match":false}
        ])
    );
    assert_eq!(r[1][0]["text"], "page");
    assert!(r[2..].iter().all(|v| v["ok"] == true));
    let req = worker.join().unwrap();
    assert_eq!(
        req[8].1["params"],
        json!({"name":"notion-create-pages","arguments":{
            "pages":[{"properties":{"title":"A"},"content":"# One"}],"parent":{"page_id":"root"}
        }})
    );
    for (i, args) in [
        (
            11,
            json!({"page_id":"p","command":"update_properties","properties":{"title":"B"}}),
        ),
        (
            12,
            json!({"page_id":"p","command":"replace_content","new_str":"two"}),
        ),
        (
            15,
            json!({"page_id":"p","command":"insert_content","content":"three"}),
        ),
    ] {
        assert_eq!(
            req[i].1["params"],
            json!({"name":"notion-update-page","arguments":args})
        );
    }
    assert_eq!(req[12].1["id"], 3);
    assert_eq!(
        req[18].1["params"],
        json!({"name":"notion-delete-pages","arguments":{"page_ids":["p"],"user_confirmed":true}})
    );
    assert_eq!(req[0].1["method"], "initialize");
    assert_eq!(req[1].1["method"], "notifications/initialized");
    assert_eq!(
        req[2].1["params"],
        json!({"name":"notion-search","arguments":{"query":"foo"}})
    );
    assert_eq!(
        req[5].1["params"],
        json!({"name":"notion-fetch","arguments":{"id":"p"}})
    );
}

#[test]
fn mcp_partial_update_keeps_detail_without_credentials() {
    let tmp = Temp::new("partial");
    let path = tmp.0.join("mock.json");
    fs::write(&path, r#"{"access_token":"private-diagnostic"}"#).unwrap();
    let (url, worker) = http(vec![
        (200, r#"{"id":1,"result":{}}"#),
        (202, ""),
        (
            200,
            r#"{"id":2,"result":{"structuredContent":{"ok":true}}}"#,
        ),
        (
            200,
            r#"{"id":3,"result":{"isError":true,"content":[{"text":"Invalid content private-diagnostic Authorization: Bearer hidden-value"}]}}"#,
        ),
    ]);
    let mut c = server();
    c.env("NOTION_MCP_URL", url).env("NOTION_TOKEN_FILE", path);
    let replies = send(
        &mut c,
        &[call(
            "notion.update",
            json!({"page_id":"p","title":"new","content":"body"}),
        )],
    );
    worker.join().unwrap();
    let result = &replies[0]["result"];
    assert_eq!(result["isError"], true);
    let body = &result["structuredContent"];
    assert_eq!(body["ok"], false);
    assert_eq!(body["partial"], true);
    assert_eq!(body["title_updated"], true);
    assert_eq!(body["content_updated"], false);
    assert_eq!(body["error_code"], "UPSTREAM_ERROR");
    assert!(
        body["message"]
            .as_str()
            .unwrap()
            .contains("Invalid content")
    );
    assert!(!result.to_string().contains("hidden-value"));
}
