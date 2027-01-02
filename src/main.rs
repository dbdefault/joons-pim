use serde_json::{Value as V, json};
use std::{
    borrow::Cow,
    env,
    io::{self, BufRead, Write},
    process::Command,
};
mod google;
mod notion;

type Error = (&'static str, Cow<'static, str>);
type Result<T> = std::result::Result<T, Error>;
pub(crate) fn invalid(field: &str, constraint: &str) -> Error {
    (
        "INVALID_ARGUMENTS",
        Cow::Owned(format!("Invalid argument `{field}`: {constraint}.")),
    )
}

fn expected(p: &V) -> String {
    match p["type"].as_str() {
        Some("boolean") => "boolean".into(),
        Some("integer") => {
            let min = p["minimum"].as_u64().unwrap_or(0);
            let max = p["maximum"].as_u64().unwrap_or(u64::MAX);
            format!("integer in range {min}..={max}")
        }
        _ if p["anyOf"].is_array() => p["anyOf"]
            .as_array()
            .unwrap()
            .iter()
            .map(expected)
            .collect::<Vec<_>>()
            .join(" or "),
        _ if p["enum"].as_array().is_some_and(|v| v == &[json!("")]) => "empty string".into(),
        _ if p["enum"].is_array() => format!("one of {}", p["enum"]),
        _ if p["format"] == "date-time" => "RFC 3339 date-time string".into(),
        _ if p.get("minLength").is_some() => "non-empty string".into(),
        _ => "string".into(),
    }
}
pub(crate) fn next_cursor(
    seen: &mut std::collections::HashSet<String>,
    cursor: Option<&str>,
) -> Result<String> {
    let cursor = cursor.filter(|s| !s.is_empty()).ok_or(UPSTREAM)?;
    if !seen.insert(cursor.to_owned()) {
        return Err(UPSTREAM);
    }
    Ok(cursor.to_owned())
}

const UPSTREAM: Error = (
    "UPSTREAM_ERROR",
    Cow::Borrowed("Provider failed or returned an unexpected response."),
);
const MISSING: Error = (
    "EXECUTABLE_NOT_FOUND",
    Cow::Borrowed("Install the required CLI or set its executable path."),
);

fn error_text(data: &V) -> Option<&str> {
    [
        "/error/message",
        "/message",
        "/error",
        "/structuredContent/error/message",
        "/structuredContent/message",
        "/structuredContent/error",
        "/content/0/text",
    ]
    .iter()
    .find_map(|path| data.pointer(path)?.as_str())
    .or_else(|| data.as_str())
}

fn detailed(fallback: Error, text: &str, secrets: &[&str]) -> Error {
    let parsed = serde_json::from_str::<V>(text).ok();
    let mut message = parsed
        .as_ref()
        .and_then(error_text)
        .unwrap_or(text)
        .trim()
        .to_owned();
    if message.is_empty() {
        return fallback;
    }
    let key = env::var("NOTION_API_KEY").unwrap_or_default();
    let google = env::var("GOOGLE_WORKSPACE_CLI_TOKEN").unwrap_or_default();
    for secret in secrets
        .iter()
        .copied()
        .chain([key.as_str(), google.as_str()])
        .filter(|s| !s.is_empty())
    {
        message = message.replace(secret, "[redacted]");
    }
    let lower = message.to_ascii_lowercase();
    if let Some(i) = [
        "authorization",
        "bearer",
        "basic ",
        "token",
        "secret",
        "password",
        "api_key",
        "api-key",
        "apikey",
        "cookie",
        "session-id",
        "ntn_",
        "ya29.",
        "aiza",
        "private key",
        "credential",
        "oauth",
        "eyj",
    ]
    .iter()
    .filter_map(|p| lower.find(p))
    .min()
    {
        message.truncate(i);
        message.push_str("[redacted]");
    }
    (fallback.0, Cow::Owned(message.chars().take(300).collect()))
}

fn command(program: &str) -> Command {
    let mut c = Command::new(program);
    c.env_remove("NOTION_API_KEY")
        .env_remove("NOTION_TOKEN_FILE");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x08000000);
    }
    c
}

fn catalog() -> V {
    let text = json!({"type":"string","minLength":1});
    let string = json!({"type":"string"});
    let list = json!({"type":"string","minLength":1,"default":"@default"});
    let limit = |n, max| json!({"type":"integer","minimum":1,"maximum":max,"default":n});
    let tool = |name: &str, desc: &str, props: V, required: &[&str], write: bool| {
        json!({
            "name":name,"description":desc,
            "annotations":{
                "readOnlyHint":!write,"destructiveHint":write,
                "idempotentHint":!write,"openWorldHint":true
            },
            "inputSchema":{"type":"object","properties":props,"required":required,"additionalProperties":false}
        })
    };
    let update = |name, desc, props, id, fields: &[&str]| {
        let mut t = tool(name, desc, props, &[id], true);
        t["inputSchema"]["anyOf"] = fields.iter().map(|k| json!({"required":[k]})).collect();
        t
    };
    let notion_read = {
        let mut t = tool(
            "notion.read",
            "Read a Notion page or database by ID or URL. Accepts page_id or id. Required: provide at least one of page_id or id.",
            json!({"page_id":text,"id":text}),
            &[],
            false,
        );
        t["inputSchema"]["anyOf"] = json!([{"required":["page_id"]},{"required":["id"]}]);
        t
    };
    let notion_create = {
        let mut t = tool(
            "notion.create",
            "Create a Notion page or database item. parent_id is optional (page, database, or data_source ID/URL); set parent_type ('page', 'database', 'data_source') and optional title_property (default 'title') when targeting a database. When parent_id is omitted through Notion MCP, creates a private top-level page.",
            json!({"title":text,"content":string,"parent_id":text,"parent_type":{"type":"string","enum":["page","database","data_source"]},"title_property":text}),
            &["title"],
            true,
        );
        t["inputSchema"]["dependentRequired"] =
            json!({"parent_type":["parent_id"],"title_property":["parent_id"]});
        t
    };
    json!([
        tool(
            "tasks.lists",
            "List Google task lists.",
            json!({}),
            &[],
            false
        ),
        tool(
            "tasks.list",
            "List tasks.",
            json!({"tasklist_id":list,"show_completed":{"type":"boolean","default":false},"limit":limit(50,100)}),
            &[],
            false
        ),
        tool(
            "tasks.search",
            "Match task titles or notes.",
            json!({"tasklist_id":list,"query":text,"limit":limit(20,100)}),
            &["query"],
            false
        ),
        tool(
            "tasks.create",
            "Create a task with user approval.",
            json!({"tasklist_id":list,"title":text,"notes":{"type":"string"},"due":{"type":"string","format":"date-time","description":"Google Tasks REST keeps only the scheduled date as RFC 3339 midnight UTC; any time component is not preserved."}}),
            &["title"],
            true
        ),
        tool(
            "tasks.complete",
            "Complete or reopen a task with user approval.",
            json!({"tasklist_id":list,"task_id":text,"completed":{"type":"boolean","default":true}}),
            &["task_id"],
            true
        ),
        update(
            "tasks.update",
            "Update task fields with user approval.",
            json!({"tasklist_id":list,"task_id":text,"title":text,"notes":string,"due":{"type":"string","anyOf":[{"format":"date-time"},{"enum":[""]}],"description":"Google Tasks REST keeps only the scheduled date as RFC 3339 midnight UTC; any time component is not preserved. Pass empty string to clear."},"status":{"type":"string","enum":["needsAction","completed"]}}),
            "task_id",
            &["title", "notes", "due", "status"]
        ),
        tool(
            "tasks.delete",
            "Delete a task with user approval. Deleting a task assigned from Google Docs or Chat Spaces also deletes the source task.",
            json!({"tasklist_id":list,"task_id":text}),
            &["task_id"],
            true
        ),
        tool(
            "keep.list",
            "List visible Google Keep notes.",
            json!({"limit":limit(30,100)}),
            &[],
            false
        ),
        tool(
            "keep.search",
            "Match visible Google Keep notes.",
            json!({"query":text,"limit":limit(20,100)}),
            &["query"],
            false
        ),
        tool(
            "keep.create",
            "Create a Keep note with user approval.",
            json!({"text":text,"title":string}),
            &["text"],
            true
        ),
        update(
            "keep.update",
            "Edit the unique matching Keep note with user approval. Append follows replacement.",
            json!({"query":text,"title":string,"text":string,"append":string}),
            "query",
            &["title", "text", "append"]
        ),
        tool(
            "notion.search",
            "Search Notion. Returns at most 10 results; limit maximum is 10.",
            json!({"query":text,"limit":limit(10,10)}),
            &["query"],
            false
        ),
        notion_read,
        notion_create,
        update(
            "notion.update",
            "Update a Notion page title or content with user approval.",
            json!({"page_id":text,"title":text,"content":string,"mode":{"type":"string","enum":["replace","append"],"default":"replace"}}),
            "page_id",
            &["title", "content"]
        ),
        tool(
            "notion.delete",
            "Delete a Notion page with user approval.",
            json!({"page_id":text}),
            &["page_id"],
            true
        )
    ])
}

fn valid_string(p: &V, v: &V, s: &str) -> bool {
    !s.contains('\0')
        && (p.get("minLength").is_none()
            || !s.chars().all(|c| c.is_whitespace() || c.is_control()))
        && p["enum"].as_array().is_none_or(|values| values.contains(v))
        && (p["format"] != "date-time" || chrono::DateTime::parse_from_rfc3339(s).is_ok())
        && p["anyOf"]
            .as_array()
            .is_none_or(|options| options.iter().any(|o| valid_string(o, v, s)))
}

fn validate(schema: &V, args: &mut V) -> Result<()> {
    let map = args
        .as_object_mut()
        .ok_or_else(|| invalid("arguments", "expected a JSON object"))?;
    let props = schema["properties"].as_object().unwrap();
    if map.keys().any(|k| !props.contains_key(k)) {
        return Err(("UNKNOWN_ARGUMENTS", "Remove unsupported arguments.".into()));
    }
    for (key, p) in props {
        let Some(v) = map.get(key) else {
            if let Some(default) = p.get("default") {
                map.insert(key.clone(), default.clone());
            } else if schema["required"]
                .as_array()
                .is_some_and(|required| required.iter().any(|k| k == key))
            {
                return Err(invalid(key, &format!("required; expected {}", expected(p))));
            }
            continue;
        };
        let valid = match p["type"].as_str() {
            Some("boolean") => v.is_boolean(),
            Some("integer") => v.as_u64().is_some_and(|n| {
                let min = p["minimum"].as_u64().unwrap_or(0);
                let max = p["maximum"].as_u64().unwrap_or(u64::MAX);
                n >= min && n <= max
            }),
            _ => v.as_str().is_some_and(|s| valid_string(p, v, s)),
        };
        if !valid {
            return Err(invalid(key, &format!("expected {}", expected(p))));
        }
    }
    if let Some(options) = schema["anyOf"].as_array() {
        let fields: Vec<&str> = options
            .iter()
            .filter_map(|o| o["required"][0].as_str())
            .collect();
        if !fields.iter().any(|field| map.contains_key(*field)) {
            let names = fields.join(", ");
            return Err(invalid(&names, &format!("provide at least one of {names}")));
        }
    }
    Ok(())
}

fn call(tools: &V, params: &V) -> Result<V> {
    let name = params["name"]
        .as_str()
        .ok_or_else(|| invalid("name", "required string"))?;
    let tool = tools
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == name)
        .ok_or(("UNKNOWN_TOOL", "Unknown tool.".into()))?;
    let mut args = params.get("arguments").cloned().unwrap_or(json!({}));
    validate(&tool["inputSchema"], &mut args)?;
    let limit = args["limit"].as_u64().unwrap_or_default() as usize;
    let mut data = if name.starts_with("notion.") {
        notion::run(name, &mut args, limit)?
    } else {
        google::run(name, &args, limit)?
    };
    redact(&mut data, env::var("NOTION_API_KEY").ok().as_deref());
    Ok(data)
}

fn redact(value: &mut V, key: Option<&str>) {
    match value {
        V::Object(map) => {
            map.retain(|k, _| {
                let field = k.to_ascii_lowercase().replace(['-', '_'], "");
                ![
                    "token",
                    "secret",
                    "authorization",
                    "password",
                    "apikey",
                    "cookie",
                ]
                .iter()
                .any(|s| field.contains(s))
                    && !key.is_some_and(|s| !s.is_empty() && k.contains(s))
            });
            for v in map.values_mut() {
                redact(v, key);
            }
        }
        V::Array(a) => {
            for v in a {
                redact(v, key);
            }
        }
        V::String(s) => {
            if let Some(k) = key.filter(|k| !k.is_empty()) {
                *s = s.replace(k, "[redacted]");
            }
            let lower = s.to_ascii_lowercase();
            if [
                "bearer ",
                "access_token",
                "refresh_token",
                "secret_",
                "ntn_",
                "ya29.",
                "api_key",
                "password=",
            ]
            .iter()
            .any(|p| lower.contains(p))
            {
                *s = "[redacted]".into();
            }
        }
        _ => (),
    }
}

fn rpc(tools: &V, line: &str) -> Option<V> {
    let error = |id: &V, code, msg: &str| json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":msg}});
    let Ok(req) = serde_json::from_str::<V>(line) else {
        return Some(error(&V::Null, -32700, "Parse error"));
    };
    if req["jsonrpc"] != "2.0"
        || !req["method"].is_string()
        || matches!(req["id"], V::Object(_) | V::Array(_) | V::Bool(_))
    {
        return Some(error(&V::Null, -32600, "Invalid request"));
    }
    let id = req.get("id")?;
    let params = &req["params"];
    let result = match req["method"].as_str()? {
        "initialize" => {
            let version = params["protocolVersion"]
                .as_str()
                .filter(|v| {
                    matches!(
                        *v,
                        "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25"
                    )
                })
                .unwrap_or("2025-06-18");
            json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":{"name":"joons-pim","version":env!("CARGO_PKG_VERSION")}})
        }
        "ping" => json!({}),
        "tools/list" => json!({"tools":tools}),
        "tools/call" => {
            let body = match call(tools, params) {
                Ok(data) => json!({"ok":true,"data":data}),
                Err(("PARTIAL_UPDATE", msg)) => json!({
                    "ok":false,"partial":true,"title_updated":true,"content_updated":false,
                    "error_code":"UPSTREAM_ERROR","message":msg
                }),
                Err(("PARTIAL_UPDATE_CONTENT", msg)) => json!({
                    "ok":false,"partial":true,"title_updated":false,"content_updated":true,
                    "error_code":"UPSTREAM_ERROR","message":msg
                }),
                Err(("PARTIAL_UPDATE_BOTH", msg)) => json!({
                    "ok":false,"partial":true,"title_updated":true,"content_updated":true,
                    "error_code":"UPSTREAM_ERROR","message":msg
                }),
                Err((code, msg)) => json!({"ok":false,"error_code":code,"message":msg}),
            };
            json!({"isError":body["ok"]==false,"content":[{"type":"text","text":body.to_string()}],"structuredContent":body})
        }
        _ => return Some(error(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

fn parse_only(args: &[String]) -> std::result::Result<Option<&str>, String> {
    let mut iter = args.iter().skip(1);
    let mut only = None;
    while let Some(arg) = iter.next() {
        if arg == "--only" {
            let val = iter
                .next()
                .map(String::as_str)
                .ok_or_else(|| "--only requires a value: notion or google".to_owned())?;
            if !matches!(val, "notion" | "google") {
                return Err(format!(
                    "invalid --only value {val:?}: expected notion or google"
                ));
            }
            only = Some(val);
        } else if let Some(val) = arg.strip_prefix("--only=") {
            if !matches!(val, "notion" | "google") {
                return Err(format!(
                    "invalid --only value {val:?}: expected notion or google"
                ));
            }
            only = Some(val);
        } else if arg.starts_with("--only") {
            return Err(format!(
                "invalid --only flag {arg:?}: expected --only notion|google or --only=notion|google"
            ));
        }
    }
    Ok(only)
}

fn filtered_catalog(only: Option<&str>) -> std::result::Result<V, String> {
    let mut list = catalog();
    if let (Some(group), Some(arr)) = (only, list.as_array_mut()) {
        match group {
            "notion" => arr.retain(|t| t["name"].as_str().unwrap_or("").starts_with("notion.")),
            "google" => arr.retain(|t| {
                let name = t["name"].as_str().unwrap_or("");
                name.starts_with("keep.") || name.starts_with("tasks.")
            }),
            _ => {
                return Err(format!(
                    "invalid --only value {group:?}: expected notion or google"
                ));
            }
        }
    }
    Ok(list)
}

fn main() -> io::Result<()> {
    let args: Vec<String> = env::args().collect();
    let only = parse_only(&args).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let tools =
        filtered_catalog(only).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let mut out = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        if let Some(response) = rpc(&tools, &line?) {
            writeln!(out, "{response}")?;
            out.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn filtered_servers_exclude_other_providers_writes() {
        for (group, count, excluded) in [
            ("google", 11, "notion.delete"),
            ("notion", 5, "tasks.delete"),
        ] {
            let tools = filtered_catalog(Some(group)).unwrap();
            assert_eq!(tools.as_array().unwrap().len(), count);
            assert_eq!(
                call(&tools, &json!({"name":excluded})).unwrap_err().0,
                "UNKNOWN_TOOL"
            );
        }
    }
    #[test]
    fn parse_only_accepts_valid_values_and_rejects_invalid_or_missing() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        assert_eq!(parse_only(&s(&["joons-pim"])).unwrap(), None);
        assert_eq!(
            filtered_catalog(None).unwrap().as_array().unwrap().len(),
            16
        );
        assert_eq!(
            parse_only(&s(&["joons-pim", "--only", "notion"])).unwrap(),
            Some("notion")
        );
        assert_eq!(
            filtered_catalog(Some("notion"))
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            5
        );
        assert_eq!(
            parse_only(&s(&["joons-pim", "--only=google"])).unwrap(),
            Some("google")
        );
        assert_eq!(
            filtered_catalog(Some("google"))
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            11
        );
        for bad in [
            s(&["joons-pim", "--only"]),
            s(&["joons-pim", "--only", "notoin"]),
            s(&["joons-pim", "--only=notoin"]),
            s(&["joons-pim", "--only="]),
            s(&["joons-pim", "--only:google"]),
            s(&["joons-pim", "--onlygoogle"]),
        ] {
            assert!(parse_only(&bad).is_err(), "expected error for {bad:?}");
        }
        assert!(filtered_catalog(Some("notoin")).is_err());
    }
    #[test]
    fn notifications_never_execute_writes() {
        assert!(rpc(&catalog(),r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"tasks.create","arguments":{"title":""}}}"#).is_none());
    }
    #[test]
    fn rejects_invalid_requests() {
        let tools = catalog();
        for (input, code) in [
            ("{", -32700),
            ("{}", -32600),
            (r#"{"jsonrpc":"2.0","method":"x","id":2}"#, -32601),
        ] {
            assert_eq!(rpc(&tools, input).unwrap()["error"]["code"], code);
        }
    }
    #[test]
    fn tasks_update_validates_due_format_and_allows_clear() {
        let tools = catalog();
        let schema = &tools
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "tasks.update")
            .unwrap()["inputSchema"];
        for due in ["", "2026-12-01T12:00:00Z", "2026-12-01T00:00:00+09:00"] {
            let mut args = json!({"task_id":"t","due":due});
            assert!(validate(schema, &mut args).is_ok(), "due={due:?}");
        }
        for due in ["tomorrow", "2026-02-30T00:00:00Z", " "] {
            let mut args = json!({"task_id":"t","due":due});
            let err = validate(schema, &mut args).unwrap_err();
            assert_eq!(err.0, "INVALID_ARGUMENTS", "due={due:?}");
            assert!(err.1.contains("due") && err.1.contains("RFC 3339"));
        }
    }

    #[test]
    fn nested_auth_fields_are_removed() {
        let mut data =
            json!({"items":[{"accessToken":"x","api_key":"x","title":"Bearer x","body":"fine"}]});
        redact(&mut data, None);
        assert_eq!(
            data,
            json!({"items":[{"title":"[redacted]","body":"fine"}]})
        );
    }
    #[test]
    fn notion_create_allows_title_only_and_rejects_orphaned_parent_options() {
        let tools = catalog();
        let tool = tools
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "notion.create")
            .unwrap();
        assert!(!tool["description"].as_str().unwrap().contains("with user approval"));
        assert_eq!(
            tool["inputSchema"]["dependentRequired"],
            json!({"parent_type":["parent_id"],"title_property":["parent_id"]})
        );
        let mut ok_args = json!({"title":"x"});
        assert!(validate(&tool["inputSchema"], &mut ok_args).is_ok());
        for args in [
            json!({"title":"x","parent_type":"database"}),
            json!({"title":"x","title_property":"할일"}),
        ] {
            let err = call(&tools, &json!({"name":"notion.create","arguments":args})).unwrap_err();
            assert_eq!(err.0, "INVALID_ARGUMENTS", "args={args}");
            assert!(err.1.contains("parent_id"), "err={err:?}");
        }
    }
}
