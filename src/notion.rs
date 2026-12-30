use super::{
    Cow, Error, MISSING, Result, UPSTREAM, V, command, detailed, env, error_text, invalid, json,
    redact,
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

struct Client {
    base: String,
    key: String,
    session: Option<String>,
    version: Option<String>,
    title_updated: bool,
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
        if let Some(body) = body {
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
        let mut data = serde_json::from_str::<V>(text)
            .ok()
            .or_else(|| {
                text.split("\n\n")
                    .filter_map(|event| {
                        let payload = event
                            .lines()
                            .filter_map(|s| s.strip_prefix("data:"))
                            .collect::<Vec<_>>()
                            .join("\n");
                        serde_json::from_str::<V>(&payload).ok()
                    })
                    .find(|v| v.get("id").is_some())
            })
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
                    "required when creating through the REST API; provide a Notion page ID or URL",
                )
            })?;
            let mut body = json!({"parent":{"page_id":parent},"properties":properties()});
            if let Some(content) = a.get("content") {
                body["children"] = children(content);
            }
            return self.send("/pages", Some(body));
        }
        if name != "notion.read"
            && let Some(id) = a["page_id"].as_str()
        {
            let page = format!("/pages/{id}");
            if name == "notion.delete" {
                return self.request("PATCH", &page, Some(json!({"archived":true})));
            }
            let mut result = V::Null;
            if a.get("title").is_some() {
                result = self.request("PATCH", &page, Some(json!({"properties":properties()})))?;
                self.title_updated = true;
            }
            if let Some(content) = a.get("content") {
                let path = format!("/blocks/{id}/children");
                // The children endpoint only appends. Retire old blocks only after the write succeeds.
                let mut old = Vec::new();
                if a["mode"] == "replace" {
                    let mut next = path.clone();
                    loop {
                        let data = self.send(&next, None)?;
                        for block in data["results"].as_array().ok_or(UPSTREAM)? {
                            old.push(page_id(block["id"].as_str().ok_or(UPSTREAM)?, "block id")?);
                        }
                        if data["has_more"] != true {
                            break;
                        }
                        let cursor = data["next_cursor"].as_str().ok_or(UPSTREAM)?;
                        next = format!(
                            "{path}?start_cursor={}",
                            url::form_urlencoded::byte_serialize(cursor.as_bytes())
                                .collect::<String>()
                        );
                    }
                }
                result =
                    self.request("PATCH", &path, Some(json!({"children":children(content)})))?;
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
                let mut args = json!({"pages":[{"properties":{"title":a["title"]}}]});
                if let Some(content) = a.get("content") {
                    args["pages"][0]["content"] = content.clone();
                }
                if let Some(parent) = a.get("parent_id") {
                    args["parent"] = json!({"page_id":parent});
                }
                self.invoke(2, "notion-create-pages", args, 0)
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
        if client.title_updated {
            ("PARTIAL_UPDATE", err.1)
        } else {
            err
        }
    })?;
    if name == "notion.search"
        && let Some(rows) = data.get_mut("results").and_then(V::as_array_mut)
    {
        let query = a["query"]
            .as_str()
            .ok_or_else(|| invalid("query", "required non-empty string"))?
            .to_lowercase();
        for row in rows.iter_mut().filter(|row| row.is_object()) {
            let exact = ["title", "highlight", "url"]
                .iter()
                .filter_map(|field| row[field].as_str())
                .any(|s| s.to_lowercase().contains(&query));
            row["exact_match"] = json!(exact);
        }
    }
    Ok(data)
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
    fn reject_unencrypted_remote_or_injected_header() {
        assert!(Client::new("http://example.org".into(), "x".into()).is_err());
        assert!(Client::new("https://example.org".into(), "x\nbad".into()).is_err());
    }
}
