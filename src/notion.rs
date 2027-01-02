use super::{
    Cow, Error, MISSING, Result, UPSTREAM, V, command, detailed, env, error_text, invalid, json,
    next_cursor, redact,
};
use std::{io::Write, process::Stdio};
use url::Url;

const AUTH: Error = (
    "NOTION_AUTH_REQUIRED",
    Cow::Borrowed("Set NOTION_API_KEY or set NOTION_TOKEN_FILE to a valid Notion OAuth JSON file."),
);
const NOT_FOUND: Error = (
    "NOTION_NOT_FOUND",
    Cow::Borrowed("Notion object not found or not shared."),
);
const VERSION: &str = "2025-06-18";
const MAX_RICH_TEXT_CONTENT_UNITS: usize = 2000;
const MAX_RICH_TEXT_ITEMS: usize = 100;
const MAX_REQUEST_BYTES: usize = 500 * 1024;

struct Client {
    base: String,
    key: String,
    session: Option<String>,
    version: Option<String>,
    title_updated: bool,
    content_updated: bool,
}

fn safe_header(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\\'))
}

impl Client {
    fn new(base: String, key: String) -> Result<Self> {
        let url = Url::parse(&base).map_err(|_| UPSTREAM)?;
        if !(url.scheme() == "https"
            || (url.scheme() == "http"
                && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))))
        {
            return Err(UPSTREAM);
        }
        if !safe_header(&key) {
            return Err(AUTH);
        }
        Ok(Self {
            base: base.trim_end_matches('/').to_owned(),
            key,
            session: None,
            version: None,
            title_updated: false,
            content_updated: false,
        })
    }

    fn send(&mut self, path: &str, body: Option<V>) -> Result<V> {
        self.request(if body.is_some() { "POST" } else { "GET" }, path, body)
    }

    fn failure(&self, fallback: Error, text: &str) -> Error {
        detailed(
            fallback,
            text,
            &[&self.key, self.session.as_deref().unwrap_or_default()],
        )
    }

    fn request(&mut self, method: &str, path: &str, body: Option<V>) -> Result<V> {
        // curl reads its config from a private pipe, never credentials from argv.
        let mut config = format!("header = \"Authorization: Bearer {}\"\n", self.key);
        if let Some(id) = &self.session {
            config += &format!("header = \"Mcp-Session-Id: {id}\"\n");
        }
        if let Some(v) = &self.version {
            config += &format!("header = \"MCP-Protocol-Version: {v}\"\n");
        }
        if let Some(ref body) = body {
            config += &format!("data-raw = {}\n", json!(body.to_string()));
        }
        let mut curl = command("curl");
        curl.args([
            "-q",
            "--request",
            method,
            "--silent",
            "--show-error",
            "--globoff",
            "--include",
            "--suppress-connect-headers",
            "--max-time",
            "30",
            "--config",
            "-",
            "-H",
            "Content-Type: application/json",
            "-H",
            "Accept: application/json, text/event-stream",
        ]);
        if !path.is_empty() {
            curl.args(["-H", "Notion-Version: 2022-06-28"]);
        }
        let mut child = curl
            .arg(format!("{}{path}", self.base))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    MISSING
                } else {
                    UPSTREAM
                }
            })?;
        let sent = child.stdin.take().unwrap().write_all(config.as_bytes());
        let output = child.wait_with_output().map_err(|_| UPSTREAM)?;
        if !output.status.success() || sent.is_err() {
            return Err(self.failure(UPSTREAM, &String::from_utf8_lossy(&output.stderr)));
        }
        let raw = std::str::from_utf8(&output.stdout)
            .map_err(|_| UPSTREAM)?
            .replace("\r\n", "\n");
        let (headers, text) = raw.split_once("\n\n").ok_or(UPSTREAM)?;
        for line in headers.lines() {
            if let Some((k, v)) = line.split_once(':')
                && k.eq_ignore_ascii_case("mcp-session-id")
                && safe_header(v.trim())
            {
                self.session = Some(v.trim().into());
            }
        }
        match headers.split_whitespace().nth(1) {
            Some("401" | "403") => return Err(self.failure(AUTH, text)),
            Some("404") => return Err(self.failure(NOT_FOUND, text)),
            Some("200" | "201" | "202" | "204") => (),
            _ => return Err(self.failure(UPSTREAM, text)),
        }
        if text.trim().is_empty() {
            return Ok(V::Null);
        }
        let expected_id = body.as_ref().and_then(|b| b.get("id"));
        let mut data = parse_response(text, expected_id)
            .ok_or_else(|| self.failure(UPSTREAM, text))?;
        if data.get("error").is_some() || data["object"] == "error" {
            return Err(self.failure(UPSTREAM, error_text(&data).unwrap_or(text)));
        }
        let result = &data["result"];
        if path.is_empty()
            && (result["isError"] == true || result["structuredContent"]["ok"] == false)
        {
            return Err(self.failure(UPSTREAM, error_text(result).unwrap_or_default()));
        }
        redact(&mut data, Some(&self.key));
        if let Some(s) = &self.session {
            redact(&mut data, Some(s));
        }
        Ok(data)
    }
}

fn parse_response(text: &str, expected_id: Option<&V>) -> Option<V> {
    if let Ok(v) = serde_json::from_str::<V>(text) {
        return match expected_id {
            Some(id) if v.get("id") != Some(id) => None,
            _ => Some(v),
        };
    }
    text.split("\n\n")
        .filter_map(|event| {
            let payload = event
                .lines()
                .filter_map(|s| s.strip_prefix("data:"))
                .collect::<Vec<_>>()
                .join("\n");
            serde_json::from_str::<V>(&payload).ok()
        })
        .find(|v| {
            let has_outcome = v.get("result").is_some() || v.get("error").is_some();
            match expected_id {
                Some(id) => v.get("id") == Some(id) && has_outcome,
                None => v.get("id").is_some() && has_outcome,
            }
        })
}

impl Client {
    fn rest(&mut self, name: &str, a: &V, limit: usize) -> Result<V> {
        let properties =
            || json!({"title":{"title":[{"type":"text","text":{"content":a["title"]}}]}});
        let children = |content: &V| {
            json!([{"object":"block","type":"paragraph","paragraph":{
                "rich_text":[{"type":"text","text":{"content":content}}]
            }}])
        };
        if name == "notion.create" {
            let parent = a.get("parent_id").ok_or_else(|| {
                invalid(
                    "parent_id",
                    "required when creating through the REST API; provide a Notion page or database ID or URL",
                )
            })?;
            let title_prop = a
                .get("title_property")
                .and_then(V::as_str)
                .unwrap_or("title");
            let props = json!({title_prop:{"title":[{"type":"text","text":{"content":a["title"]}}]}});
            let build_body = |key: &str| {
                let mut body = json!({"parent":{key:parent},"properties":props});
                if let Some(content) = a.get("content") {
                    body["children"] = children(content);
                }
                body
            };
            let page_body = build_body("page_id");
            validate_request_body(&page_body)?;
            return match a.get("parent_type").and_then(V::as_str) {
                Some("database" | "data_source") => {
                    let db_body = build_body("database_id");
                    validate_request_body(&db_body)?;
                    self.send("/pages", Some(db_body))
                }
                Some("page") => self.send("/pages", Some(page_body)),
                _ => match self.send("/pages", Some(page_body)) {
                    Err(("NOTION_NOT_FOUND", _)) => {
                        let db_body = build_body("database_id");
                        validate_request_body(&db_body)?;
                        self.send("/pages", Some(db_body))
                    }
                    other => other,
                },
            };
        }
        if name != "notion.read"
            && let Some(id) = a["page_id"].as_str()
        {
            let page = format!("/pages/{id}");
            if name == "notion.delete" {
                return self.request("PATCH", &page, Some(json!({"archived":true})));
            }
            let title_body = a
                .get("title")
                .map(|_| json!({"properties": properties()}));
            let content_body = a
                .get("content")
                .map(|content| json!({"children": children(content)}));
            if let Some(body) = &title_body {
                validate_request_body(body)?;
            }
            if let Some(body) = &content_body {
                validate_request_body(body)?;
            }
            let path = format!("/blocks/{id}/children");
            // Preflight all paginated children before the first mutation so protected blocks cause 0 writes.
            let mut old = Vec::new();
            if content_body.is_some() && a["mode"] == "replace" {
                let mut next = path.clone();
                let mut seen = std::collections::HashSet::new();
                loop {
                    let data = self.send(&next, None)?;
                    for block in data["results"].as_array().ok_or(UPSTREAM)? {
                        old.push(block_to_archive(block)?);
                    }
                    if data["has_more"] != true {
                        break;
                    }
                    let cursor = next_cursor(&mut seen, data["next_cursor"].as_str())?;
                    next = format!(
                        "{path}?start_cursor={}",
                        url::form_urlencoded::byte_serialize(cursor.as_bytes())
                            .collect::<String>()
                    );
                }
            }
            let mut result = V::Null;
            if let Some(body) = title_body {
                result = self.request("PATCH", &page, Some(body))?;
                self.title_updated = true;
            }
            if let Some(body) = content_body {
                result = self.request("PATCH", &path, Some(body))?;
                self.content_updated = true;
                for block in old {
                    self.request(
                        "PATCH",
                        &format!("/blocks/{block}"),
                        Some(json!({"archived":true})),
                    )?;
                }
            }
            return Ok(result);
        }
        if let Some(q) = a.get("query") {
            let mut data = self.send("/search", Some(json!({"query":q,"page_size":limit})))?;
            data["results"]
                .as_array_mut()
                .ok_or(UPSTREAM)?
                .truncate(limit);
            return Ok(data);
        }
        let id = a["page_id"]
            .as_str()
            .or_else(|| a["id"].as_str())
            .ok_or_else(|| invalid("page_id, id", "provide at least one of page_id or id"))?;
        match self.send(&format!("/pages/{id}"), None) {
            Ok(page) if page.is_object() => {
                let children = self.send(&format!("/blocks/{id}/children"), None)?;
                Ok(json!({"page":page,"children":children}))
            }
            Err(("NOTION_NOT_FOUND", _)) => {
                self.send(&format!("/databases/{id}/query"), Some(json!({})))
            }
            Err(e) => Err(e),
            _ => Err(UPSTREAM),
        }
    }

    fn mcp(&mut self, name: &str, a: &V, limit: usize) -> Result<V> {
        let init=self.send("",Some(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":VERSION,"clientInfo":{"name":"joons-pim","version":env!("CARGO_PKG_VERSION")},"capabilities":{}
        }})))?;
        if !init["result"].is_object() {
            return Err(UPSTREAM);
        }
        let version = init["result"]["protocolVersion"]
            .as_str()
            .unwrap_or(VERSION);
        if !safe_header(version) {
            return Err(UPSTREAM);
        }
        self.version = Some(version.to_owned());
        self.send(
            "",
            Some(json!({"jsonrpc":"2.0","method":"notifications/initialized"})),
        )?;
        let id = a["page_id"].as_str().or_else(|| a["id"].as_str());
        match name {
            "notion.search" => self.invoke(2, "notion-search", json!({"query":a["query"]}), limit),
            "notion.read" => self.invoke(
                2,
                "notion-fetch",
                json!({"id": id.ok_or_else(|| invalid("page_id, id", "provide at least one of page_id or id"))?}),
                0,
            ),
            "notion.create" => {
                let title_prop = a
                    .get("title_property")
                    .and_then(V::as_str)
                    .unwrap_or("title");
                let mut base_args = json!({"pages":[{"properties":{title_prop:a["title"]}}]});
                if let Some(content) = a.get("content") {
                    base_args["pages"][0]["content"] = content.clone();
                }
                let Some(parent) = a.get("parent_id") else {
                    return self.invoke(2, "notion-create-pages", base_args, 0);
                };
                let keys: &[&str] = match a.get("parent_type").and_then(V::as_str) {
                    Some("page") => &["page_id"],
                    Some("database") => &["database_id"],
                    Some("data_source") => &["data_source_id"],
                    _ => &["page_id", "data_source_id", "database_id"],
                };
                let mut last_err = UPSTREAM;
                for (i, key) in keys.iter().enumerate() {
                    let mut args = base_args.clone();
                    args["parent"] = json!({*key: parent});
                    match self.invoke(2 + i as u32, "notion-create-pages", args, 0) {
                        Ok(v) => return Ok(v),
                        Err(e) if i + 1 < keys.len() && e.1.contains("Could not find") => {
                            last_err = e;
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(last_err)
            }
            "notion.delete" => self.invoke(
                2,
                "notion-delete-pages",
                json!({"page_ids":[id.ok_or_else(|| invalid("page_id", "required for this tool"))?],"user_confirmed":true}),
                0,
            ),
            "notion.update" => {
                let id = id.ok_or_else(|| invalid("page_id", "required for this tool"))?;
                let mut result = V::Null;
                let mut request_id = 2;
                if let Some(title) = a.get("title") {
                    result = self.invoke(
                        request_id,
                        "notion-update-page",
                        json!({
                            "page_id":id,"command":"update_properties","properties":{"title":title}
                        }),
                        0,
                    )?;
                    request_id += 1;
                    self.title_updated = true;
                }
                if let Some(content) = a.get("content") {
                    let args = if a["mode"] == "append" {
                        json!({"page_id":id,"command":"insert_content","content":content})
                    } else {
                        json!({"page_id":id,"command":"replace_content","new_str":content})
                    };
                    result = self.invoke(request_id, "notion-update-page", args, 0)?;
                }
                Ok(result)
            }
            _ => Err(invalid("name", "must name a supported Notion tool")),
        }
    }

    fn invoke(&mut self, id: u32, name: &str, args: V, limit: usize) -> Result<V> {
        let reply=self.send("",Some(json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})))?;
        let result = &reply["result"];
        if !result.is_object() {
            return Err(UPSTREAM);
        }
        let mut data = result
            .get("structuredContent")
            .cloned()
            .unwrap_or_else(|| result["content"].clone());
        if data.is_null() {
            return Err(UPSTREAM);
        }
        if limit > 0 {
            if let Some(text) = data.pointer("/0/text").and_then(V::as_str)
                && let Ok(parsed) = serde_json::from_str::<V>(text)
                && parsed["results"].is_array()
            {
                data = parsed;
            }
            if let Some(rows) = data.get_mut("results").and_then(V::as_array_mut) {
                rows.truncate(limit);
            }
            if let Some(rows) = data.as_array_mut() {
                rows.truncate(limit);
            }
        }
        Ok(data)
    }
}

fn page_id(input: &str, field: &str) -> Result<String> {
    let input = input.strip_prefix("collection://").unwrap_or(input);
    let invalid_id = || {
        invalid(
            field,
            "expected a Notion ID or notion.so/notion.site/notion.com URL containing a 32-character hex ID",
        )
    };
    let uuid = |s: &str| {
        let hex: String = s.chars().filter(|&c| c != '-').collect();
        hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit())
    };
    let valid = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    };
    if valid(input) {
        return Ok(if uuid(input) {
            input.to_ascii_lowercase()
        } else {
            input.into()
        });
    }
    let url = Url::parse(input).map_err(|_| invalid_id())?;
    let host = url.host_str().ok_or_else(invalid_id)?;
    if !["notion.so", "notion.site", "notion.com"]
        .iter()
        .any(|d| host == *d || host.ends_with(&format!(".{d}")))
    {
        return Err(invalid_id());
    }
    let slug = url
        .path()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .ok_or_else(invalid_id)?;
    for n in [36, 32] {
        if slug.len() >= n
            && let Some(s) = slug.get(slug.len() - n..)
        {
            let hex = s.replace('-', "");
            if hex.len() == 32 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Ok(s.to_ascii_lowercase());
            }
        }
    }
    if valid(slug) {
        Ok(if uuid(slug) {
            slug.to_ascii_lowercase()
        } else {
            slug.into()
        })
    } else {
        Err(invalid_id())
    }
}

pub fn run(name: &str, a: &mut V, limit: usize) -> Result<V> {
    if name == "notion.create"
        && a.get("parent_id").is_none()
        && (a.get("parent_type").is_some() || a.get("title_property").is_some())
    {
        return Err(invalid(
            "parent_id",
            "required when parent_type or title_property is provided",
        ));
    }
    for field in ["page_id", "parent_id", "id"] {
        if let Some(input) = a[field].as_str() {
            a[field] = V::String(page_id(input, field)?);
        }
    }
    let mut client;
    let result = if let Some(key) = env::var("NOTION_API_KEY").ok().filter(|k| !k.is_empty()) {
        let mut base =
            env::var("NOTION_API_BASE").unwrap_or_else(|_| "https://api.notion.com".into());
        base = base.trim_end_matches('/').to_owned();
        if !base.ends_with("/v1") {
            base.push_str("/v1");
        }
        client = Client::new(base, key)?;
        client.rest(name, a, limit)
    } else {
        let path = env::var_os("NOTION_TOKEN_FILE").ok_or(AUTH)?;
        let file = std::fs::File::open(path).map_err(|_| AUTH)?;
        let oauth: V = serde_json::from_reader(file).map_err(|_| AUTH)?;
        let key = oauth["access_token"].as_str().ok_or(AUTH)?;
        let base =
            env::var("NOTION_MCP_URL").unwrap_or_else(|_| "https://mcp.notion.com/mcp".into());
        client = Client::new(base, key.into())?;
        client.mcp(name, a, limit)
    };
    let mut data = result.map_err(|err| {
        partial_error(client.title_updated, client.content_updated, err)
    })?;
    if name == "notion.search"
        && let Some(rows) = data.get_mut("results").and_then(V::as_array_mut)
    {
        let query = a["query"]
            .as_str()
            .ok_or_else(|| invalid("query", "required non-empty string"))?
            .to_lowercase();
        for row in rows.iter_mut().filter(|row| row.is_object()) {
            let exact = row_exact_match(row, &query);
            row["exact_match"] = json!(exact);
        }
    }
    Ok(data)
}

fn validate_rich_text_limits(value: &V) -> Result<()> {
    match value {
        V::Object(map) => {
            for (k, v) in map {
                if matches!(k.as_str(), "rich_text" | "title")
                    && let Some(items) = v.as_array()
                    && items.len() > MAX_RICH_TEXT_ITEMS
                {
                    return Err(invalid(
                        k,
                        "rich_text array exceeds 100 items limit; refusing without truncating",
                    ));
                }
                if k == "text"
                    && let Some(content) = v.get("content").and_then(V::as_str)
                    && content.encode_utf16().count() > MAX_RICH_TEXT_CONTENT_UNITS
                {
                    return Err(invalid(
                        "content",
                        "text.content exceeds 2000 UTF-16 units limit; refusing without truncating",
                    ));
                }
                validate_rich_text_limits(v)?;
            }
        }
        V::Array(items) => {
            for item in items {
                validate_rich_text_limits(item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_request_body(body: &V) -> Result<()> {
    let size = serde_json::to_vec(body).map_err(|_| UPSTREAM)?.len();
    if size > MAX_REQUEST_BYTES {
        return Err(invalid(
            "request",
            "Notion request body exceeds 500KB limit; refusing without truncating",
        ));
    }
    validate_rich_text_limits(body)
}

fn block_to_archive(block: &V) -> Result<String> {
    if matches!(block["type"].as_str(), Some("child_page" | "child_database")) {
        return Err(invalid(
            "mode",
            "replace is refused when the page contains child_page or child_database blocks",
        ));
    }
    page_id(block["id"].as_str().ok_or(UPSTREAM)?, "block id")
}

fn partial_error(title_updated: bool, content_updated: bool, err: Error) -> Error {
    match (title_updated, content_updated) {
        (true, true) => ("PARTIAL_UPDATE_BOTH", err.1),
        (true, false) => ("PARTIAL_UPDATE", err.1),
        (false, true) => ("PARTIAL_UPDATE_CONTENT", err.1),
        (false, false) => err,
    }
}

fn rich_text_match(items: &[V], query: &str) -> bool {
    let text: String = items
        .iter()
        .filter_map(|item| item["plain_text"].as_str())
        .collect();
    text.to_lowercase().contains(query)
}

fn row_exact_match(row: &V, query: &str) -> bool {
    if ["title", "highlight", "url"]
        .iter()
        .filter_map(|field| row[field].as_str())
        .any(|s| s.to_lowercase().contains(query))
    {
        return true;
    }
    if let Some(items) = row["title"].as_array()
        && rich_text_match(items, query)
    {
        return true;
    }
    row["properties"]
        .as_object()
        .into_iter()
        .flat_map(|props| props.values())
        .filter(|prop| prop["type"] == "title")
        .filter_map(|prop| prop["title"].as_array())
        .any(|items| rich_text_match(items, query))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn url_drops_title_and_view_id() {
        let id = "123456789abcdef0123456789abcdef0";
        for slug in ["a", "Example"] {
            assert_eq!(
                page_id(&format!("https://www.notion.so/{slug}-{id}?v=view"), "id").unwrap(),
                id
            );
        }
        for invalid in ["https://notion.so.invalid/example", "../users"] {
            let err = page_id(invalid, "page_id").unwrap_err();
            assert_eq!(err.0, "INVALID_ARGUMENTS");
            assert!(err.1.contains("page_id"));
        }
    }
    #[test]
    fn uuid_and_url_hex_are_lowercased() {
        let id = "123456789abcdef0123456789abcdef0";
        let upper = id.to_ascii_uppercase();
        assert_eq!(page_id(&upper, "page_id").unwrap(), id);
        assert_eq!(
            page_id(
                &format!("https://www.notion.so/Example-{upper}?v=view"),
                "id"
            )
            .unwrap(),
            id
        );
    }
    #[test]
    fn collection_url_prefix_is_stripped() {
        let id = "c379c7d6-7aec-4ab1-a2d7-d29cd918546b";
        assert_eq!(
            page_id(&format!("collection://{id}"), "parent_id").unwrap(),
            id
        );
    }
    #[test]
    fn reject_unencrypted_remote_or_injected_header() {
        assert!(Client::new("http://example.org".into(), "x".into()).is_err());
        assert!(Client::new("https://example.org".into(), "x\nbad".into()).is_err());
    }
    #[test]
    fn exact_match_checks_nested_rest_title_plain_text() {
        let row = json!({
            "object": "page",
            "properties": {
                "Status": {"type": "select", "select": {"name": "Alpha"}},
                "Name": {
                    "type": "title",
                    "title": [
                        {"type": "text", "plain_text": "Project "},
                        {"type": "text", "plain_text": "Phoenix"}
                    ]
                }
            }
        });
        assert!(row_exact_match(&row, "project phoenix"));
        assert!(row_exact_match(&row, "phoenix"));
        assert!(!row_exact_match(&row, "alpha"));
        let top = json!({"title": "Top Match", "highlight": "", "url": "https://notion.so/x"});
        assert!(row_exact_match(&top, "top match"));
        assert!(row_exact_match(&top, "notion.so/x"));
    }
    #[test]
    fn sse_matches_expected_id_and_skips_intervening_ping() {
        let sse = concat!(
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":41,\"method\":\"ping\"}\n\n",
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"notifications/progress\"}\n\n",
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}\n\n",
        );
        let parsed = parse_response(sse, Some(&json!(2))).unwrap();
        assert_eq!(parsed["id"], 2);
        assert_eq!(parsed["result"]["content"][0]["text"], "ok");
        assert!(parse_response(sse, Some(&json!(99))).is_none());
    }
    #[test]
    fn create_rejects_parent_type_or_title_property_without_parent_id() {
        for mut args in [
            json!({"title":"x","parent_type":"database"}),
            json!({"title":"x","title_property":"할일"}),
        ] {
            let err = run("notion.create", &mut args, 0).unwrap_err();
            assert_eq!(err.0, "INVALID_ARGUMENTS", "args={args}");
            assert!(err.1.contains("parent_id"), "err={err:?}");
        }
    }
    #[test]
    fn partial_error_reports_title_and_content_flags() {
        let base = ("UPSTREAM_ERROR", Cow::Borrowed("archive failed"));
        assert_eq!(partial_error(false, false, base.clone()).0, "UPSTREAM_ERROR");
        assert_eq!(partial_error(true, false, base.clone()).0, "PARTIAL_UPDATE");
        assert_eq!(
            partial_error(false, true, base.clone()).0,
            "PARTIAL_UPDATE_CONTENT"
        );
        assert_eq!(
            partial_error(true, true, base).0,
            "PARTIAL_UPDATE_BOTH"
        );
    }
    #[test]
    fn parse_response_enforces_expected_id_on_plain_json() {
        let body = r#"{"id":99,"result":{}}"#;
        assert!(parse_response(body, Some(&json!(2))).is_none());
        assert_eq!(parse_response(body, Some(&json!(99))).unwrap()["id"], 99);
        assert_eq!(parse_response(body, None).unwrap()["id"], 99);
    }
    #[test]
    fn exact_match_checks_top_level_title_rich_text_array() {
        let row = json!({
            "title": [
                {"type": "text", "plain_text": "Top "},
                {"type": "text", "plain_text": "Rich"}
            ]
        });
        assert!(row_exact_match(&row, "top rich"));
        assert!(row_exact_match(&row, "rich"));
        assert!(!row_exact_match(&row, "other"));
    }
    #[test]
    fn replace_refuses_child_page_and_child_database_blocks() {
        let id = "123456789abcdef0123456789abcdef0";
        for kind in ["child_page", "child_database"] {
            let err = block_to_archive(&json!({"id": id, "type": kind})).unwrap_err();
            assert_eq!(err.0, "INVALID_ARGUMENTS", "kind={kind}");
            assert!(err.1.contains(kind) || err.1.contains("child_page"));
        }
        assert_eq!(
            block_to_archive(&json!({"id": id, "type": "paragraph"})).unwrap(),
            id
        );
    }

    #[test]
    fn input_limits_enforce_utf16_array_and_request_size() {
        let make_body = |text: String| {
            json!({"children":[{"object":"block","type":"paragraph","paragraph":{
                "rich_text":[{"type":"text","text":{"content":text}}]
            }}]})
        };
        assert!(validate_request_body(&make_body("가".repeat(1999))).is_ok());
        assert!(validate_request_body(&make_body("가".repeat(2000))).is_ok());
        let err = validate_request_body(&make_body("가".repeat(2001))).unwrap_err();
        assert_eq!(err.0, "INVALID_ARGUMENTS");
        assert!(err.1.contains("2000"));

        assert!(validate_request_body(&make_body("😀".repeat(1000))).is_ok());
        assert_eq!(
            validate_request_body(&make_body("😀".repeat(1001))).unwrap_err().0,
            "INVALID_ARGUMENTS"
        );

        let rt = |n: usize| {
            let items: Vec<_> = (0..n)
                .map(|_| json!({"type":"text","text":{"content":"a"}}))
                .collect();
            json!({"children":[{"object":"block","type":"paragraph","paragraph":{"rich_text":items}}]})
        };
        assert!(validate_request_body(&rt(100)).is_ok());
        let err = validate_request_body(&rt(101)).unwrap_err();
        assert_eq!(err.0, "INVALID_ARGUMENTS");
        assert!(err.1.contains("100"));

        let oversized = json!({"padding": "x".repeat(MAX_REQUEST_BYTES + 1)});
        let err = validate_request_body(&oversized).unwrap_err();
        assert_eq!(err.0, "INVALID_ARGUMENTS");
        assert!(err.1.contains("500KB"));
    }

    fn spawn_mock_server(
        responses: Vec<(String, String, String)>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_clone = seen.clone();
        let handle = std::thread::spawn(move || {
            for (expected_method, expected_path, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or_default().to_owned();
                let parts: Vec<&str> = first_line.split_whitespace().collect();
                let method = parts.first().copied().unwrap_or_default();
                let path = parts.get(1).copied().unwrap_or_default();
                seen_clone.lock().unwrap().push(format!("{method} {path}"));
                assert_eq!((method, path), (expected_method.as_str(), expected_path.as_str()));
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        (format!("http://{addr}"), seen, handle)
    }

    #[test]
    fn update_preflights_paginated_protected_child_and_limits_with_zero_mutations() {
        let pid = "123456789abcdef0123456789abcdef0";
        let b1 = "11111111111111111111111111111111";
        let b2 = "22222222222222222222222222222222";

        // Case 1: oversized content rejects before any HTTP call
        let (base, seen, handle) = spawn_mock_server(vec![]);
        let mut client = Client::new(base, "secret".into()).unwrap();
        let err = client
            .rest(
                "notion.update",
                &json!({"page_id":pid,"title":"New","content":"가".repeat(2001),"mode":"replace"}),
                10,
            )
            .unwrap_err();
        assert_eq!(err.0, "INVALID_ARGUMENTS");
        assert!(!client.title_updated && !client.content_updated);
        assert!(seen.lock().unwrap().is_empty());
        drop(handle);

        // Case 2: child_database on second paginated children page blocks title PATCH
        let (base, seen, handle) = spawn_mock_server(vec![
            (
                "GET".into(),
                format!("/blocks/{pid}/children"),
                json!({"results":[{"id":b1,"type":"paragraph"}],"has_more":true,"next_cursor":"c2"}).to_string(),
            ),
            (
                "GET".into(),
                format!("/blocks/{pid}/children?start_cursor=c2"),
                json!({"results":[{"id":b2,"type":"child_database"}],"has_more":false}).to_string(),
            ),
        ]);
        let mut client = Client::new(base, "secret".into()).unwrap();
        let err = client
            .rest(
                "notion.update",
                &json!({"page_id":pid,"title":"New","content":"Body","mode":"replace"}),
                10,
            )
            .unwrap_err();
        handle.join().unwrap();
        assert_eq!(err.0, "INVALID_ARGUMENTS");
        assert!(!client.title_updated && !client.content_updated);
        let calls = seen.lock().unwrap().clone();
        assert!(calls.iter().all(|c| c.starts_with("GET ")));
        assert_eq!(calls.len(), 2);

        // Case 3: ordinary 2-child replace preserves title -> append -> archive -> archive order
        let (base, seen, handle) = spawn_mock_server(vec![
            (
                "GET".into(),
                format!("/blocks/{pid}/children"),
                json!({"results":[{"id":b1,"type":"paragraph"},{"id":b2,"type":"paragraph"}],"has_more":false}).to_string(),
            ),
            ("PATCH".into(), format!("/pages/{pid}"), json!({"id":pid}).to_string()),
            ("PATCH".into(), format!("/blocks/{pid}/children"), json!({"results":[]}).to_string()),
            ("PATCH".into(), format!("/blocks/{b1}"), json!({"archived":true}).to_string()),
            ("PATCH".into(), format!("/blocks/{b2}"), json!({"archived":true}).to_string()),
        ]);
        let mut client = Client::new(base, "secret".into()).unwrap();
        client
            .rest(
                "notion.update",
                &json!({"page_id":pid,"title":"New","content":"Body","mode":"replace"}),
                10,
            )
            .unwrap();
        handle.join().unwrap();
        assert!(client.title_updated && client.content_updated);
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                format!("GET /blocks/{pid}/children"),
                format!("PATCH /pages/{pid}"),
                format!("PATCH /blocks/{pid}/children"),
                format!("PATCH /blocks/{b1}"),
                format!("PATCH /blocks/{b2}"),
            ]
        );
    }
}
