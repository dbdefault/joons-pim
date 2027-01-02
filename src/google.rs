use super::{
    Cow, MISSING, Result, UPSTREAM, V, command, detailed, env, error_text, json, next_cursor,
};
use std::io::{self, Read};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const GWS_AUTH: super::Error = (
    "GWS_AUTH_REQUIRED",
    Cow::Borrowed(
        "Run gws auth login --scopes https://www.googleapis.com/auth/tasks on JOONS-BRAIN",
    ),
);
const KEEP_AUTH: super::Error = (
    "KEEP_AUTH_REQUIRED",
    Cow::Borrowed("Sign in to Google Keep in Aside on JOONS-BRAIN."),
);

fn cli_failure(out: &Output, data: Option<&V>) -> super::Error {
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let text = data.and_then(error_text).unwrap_or_else(|| {
        if stderr.trim().is_empty() && data.is_none() {
            &stdout
        } else {
            &stderr
        }
    });
    detailed(UPSTREAM, text, &[])
}

fn execute(c: &mut Command) -> Result<Output> {
    execute_with_timeout(c, Duration::from_secs(30))
}

fn drain(mut pipe: impl Read + Send + 'static) -> Result<mpsc::Receiver<io::Result<Vec<u8>>>> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .spawn(move || {
            let mut bytes = Vec::new();
            let _ = tx.send(pipe.read_to_end(&mut bytes).map(|_| bytes));
        })
        .map_err(|_| UPSTREAM)?;
    Ok(rx)
}

fn execute_with_timeout(c: &mut Command, timeout: Duration) -> Result<Output> {
    const TIMEOUT: super::Error = (
        "UPSTREAM_TIMEOUT",
        Cow::Borrowed("Google command timed out; write outcome may be unknown."),
    );
    let deadline = Instant::now() + timeout;
    let mut child = c
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => MISSING,
            _ => UPSTREAM,
        })?;
    let result = (|| {
        let stdout = drain(child.stdout.take().ok_or(UPSTREAM)?)?;
        let stderr = drain(child.stderr.take().ok_or(UPSTREAM)?)?;
        let collect = |rx: mpsc::Receiver<io::Result<Vec<u8>>>| {
            rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|e| match e {
                    mpsc::RecvTimeoutError::Timeout => TIMEOUT,
                    mpsc::RecvTimeoutError::Disconnected => UPSTREAM,
                })?
                .map_err(|_| UPSTREAM)
        };
        let stdout = collect(stdout)?;
        let stderr = collect(stderr)?;
        loop {
            if let Some(status) = child.try_wait().map_err(|_| UPSTREAM)? {
                return Ok(Output { status, stdout, stderr });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(TIMEOUT);
            }
            thread::sleep(remaining.min(Duration::from_millis(10)));
        }
    })();
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

fn gws_command() -> Command {
    if let Ok(bin) = env::var("GWS_BIN") {
        return command(&bin);
    }
    #[cfg(windows)]
    if let Some(path) = env::var_os("PATH") {
        for dir in env::split_paths(&path) {
            if dir.join("gws.exe").is_file() {
                return command(&dir.join("gws.exe").to_string_lossy());
            }
            if dir.join("gws.cmd").is_file() {
                // Skip npm's cmd.exe argument expansion for JSON containing user text.
                let native = dir.join("node_modules/@googleworkspace/cli/bin/gws.exe");
                if native.is_file() {
                    return command(&native.to_string_lossy());
                }
                return command(&dir.join("gws.cmd").to_string_lossy());
            }
        }
    }
    command("gws")
}

fn gws(resource: &str, action: &str, params: &V, body: Option<V>) -> Result<V> {
    let mut c = gws_command();
    c.args(["tasks", resource, action, "--params"])
        .arg(params.to_string());
    if let Some(b) = body {
        c.arg("--json").arg(b.to_string());
    }
    let out = execute(&mut c)?;
    if action == "delete" && out.status.success() && out.stdout.trim_ascii().is_empty() {
        return Ok(
            json!({"deleted":true,"task_id":params["task"],"tasklist_id":params["tasklist"]}),
        );
    }
    let parsed = serde_json::from_slice::<V>(&out.stdout).ok();
    if out.status.success()
        && parsed
            .as_ref()
            .is_some_and(|x| x.is_object() && x.get("error").is_none())
    {
        return parsed.ok_or(UPSTREAM);
    }
    for bytes in [&out.stdout, &out.stderr] {
        let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
        if ["invalid_grant", "autherror", "401", "no credentials"]
            .iter()
            .any(|s| text.contains(s))
        {
            return Err(GWS_AUTH);
        }
    }
    Err(cli_failure(&out, parsed.as_ref()))
}

fn matches(item: &V, fields: &[&str], q: &str) -> bool {
    item.as_str().is_some_and(|s| s.to_lowercase().contains(q))
        || fields
            .iter()
            .filter_map(|k| item[k].as_str())
            .any(|s| s.to_lowercase().contains(q))
}

const MAX_PAGES: usize = 20;

fn collect_pages(
    mut fetch: impl FnMut(&V) -> Result<V>,
    mut params: V,
    limit: Option<usize>,
    preserve_meta: bool,
    mut keep: impl FnMut(&V) -> bool,
) -> Result<V> {
    let mut result = None;
    let mut items = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut truncated = false;
    for page_index in 0.. {
        let mut page = fetch(&params)?;
        let next = page
            .as_object_mut()
            .and_then(|o| o.remove("nextPageToken"))
            .and_then(|v| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned));
        if preserve_meta && result.is_none() {
            result = Some(page.clone());
        }
        if let Some(rows) = page.get("items") {
            let rows = rows.as_array().ok_or(UPSTREAM)?;
            for (i, row) in rows.iter().enumerate() {
                if !keep(row) {
                    continue;
                }
                if limit.is_some_and(|max| items.len() == max) {
                    truncated = true;
                    break;
                }
                items.push(row.clone());
                if limit.is_some_and(|max| items.len() == max)
                    && (next.is_some() || rows[i + 1..].iter().any(&mut keep))
                {
                    truncated = true;
                    break;
                }
            }
        }
        if truncated {
            break;
        }
        let Some(token) = next else {
            break;
        };
        let token = next_cursor(&mut seen, Some(&token))?;
        if page_index + 1 >= MAX_PAGES {
            truncated = true;
            break;
        }
        params["pageToken"] = json!(token);
    }
    let mut out = result.unwrap_or_else(|| json!({}));
    out["items"] = json!(items);
    if truncated {
        out["truncated"] = json!(true);
    }
    Ok(out)
}

fn search_tasks(mut params: V, q: &str, limit: usize) -> Result<V> {
    params["maxResults"] = json!(100);
    params["showCompleted"] = json!(true);
    params["showHidden"] = json!(true);
    collect_pages(
        |p| gws("tasks", "list", p, None),
        params,
        Some(limit),
        false,
        |row| matches(row, &["title", "notes"], q),
    )
}

const KEEP_CARD_SELECTOR: &str =
    r#".IZ65Hb-n0tgWb, [role="listitem"][data-id], [role="main"] [role="listitem"]"#;

const KEEP: &str = r#"const t=await openTab('https://keep.google.com/u/0/');
try {
  await sleep(3000);
  const result=await t.evaluate(async ()=>{
    const url=location.href;
    if(location.hostname!=='keep.google.com') return {url};
    /*operation*/
  });
  console.log(JSON.stringify(result));
} finally {await closeTab(t);}"#;

const KEEP_READ: &str = r#"const nodes=document.querySelectorAll('/*cards*/');
    const seen=new Set();
    const items=[];
    for(const n of nodes){
      if(typeof n.getClientRects==='function' && n.getClientRects().length===0) continue;
      if(typeof getComputedStyle==='function'){
        const s=getComputedStyle(n);
        if(s && (s.display==='none' || s.visibility==='hidden')) continue;
      }
      const text=(n.innerText||'').trim();
      if(!text || text==='메모 작성…' || text==='Take a note…') continue;
      const id=(n.getAttribute('data-id')||'').trim()||null;
      const key=id ? 'id:'+id : 'text:'+text;
      if(seen.has(key)) continue;
      seen.add(key);
      const lines=text.split(/\n+/);
      items.push({id, title:lines[0]||'', text});
    }
    return {url,items};"#;

const KEEP_WRITE: &str = r#"const a=/*arguments*/;
    const sleep=ms=>new Promise(resolve=>setTimeout(resolve,ms));
    const visible=n=>n.getClientRects().length>0 && getComputedStyle(n).visibility!=='hidden';
    const update=a.query!==undefined;
    let matched,step=update?'open note card':'open composer';
    try {
      if(update){
        const q=a.query.toLowerCase();
        const raw=[...document.querySelectorAll('/*cards*/')].filter(n=>
          visible(n) && (n.innerText||'').toLowerCase().includes(q));
        const seen=new Set();
        const cards=[];
        for(const n of raw){
          if(raw.some(o=>o!==n && o.contains(n))) continue;
          const id=(n.getAttribute('data-id')||'').trim();
          if(id){
            if(seen.has('id:'+id)) continue;
            seen.add('id:'+id);
          }
          cards.push(n);
        }
        if(cards.length===0) return {url,error_code:'NOT_FOUND',error:'Matching Keep note card not found'};
        if(cards.length>1) return {url,error_code:'AMBIGUOUS_MATCH',error:`Multiple (${cards.length}) Keep notes matched query; refine query to match exactly one.`};
        const card=cards[0];
        matched=card.innerText;
        card.click();
        await sleep(1000);
      }else{
        const trigger=document.querySelector('.IZ65Hb-vIzZGf-L9AdLc-haAclf') ||
          [...document.querySelectorAll('div')].find(d=>visible(d) &&
            ['메모 작성…','Take a note…'].includes((d.innerText||'').trim()));
        if(!trigger) throw Error('trigger not found');
        trigger.click();
        await sleep(900);
      }
      step='find title input';
      const dialog=update && [...document.querySelectorAll('[role="dialog"]')].filter(visible).at(-1);
      const root=dialog || document;
      const fields=[...root.querySelectorAll('[contenteditable="true"]')].filter(visible);
      const titles=fields.filter(n=>n.matches('[aria-label="제목"],[aria-label="Title"]'));
      const title=(update ? titles.at(-1) : titles[0]) || fields.find(n=>n.matches('[role="textbox"]')) || fields[0];
      if(!title) throw Error('visible title not found');
      step='find body input';
      const after=fields.slice(fields.indexOf(title)+1);
      const text=after.find(n=>n.matches('[role="combobox"]')) || after[0];
      if(!text || titles.includes(text)) throw Error('visible body not found');
      step='find close button';
      const buttons=[...root.querySelectorAll('[role="button"],button')].filter(n=>
        visible(n) && ['닫기','Close'].includes((n.innerText||'').trim()));
      const close=update ? buttons.at(-1) : buttons[0];
      if(!close) throw Error('visible Close button not found');
      function edit(el,value,label,append=false){
        if(value===undefined || (append && !value)) return;
        step=label;
        el.focus();
        if(document.activeElement!==el) throw Error('focus failed');
        const range=document.createRange();
        range.selectNodeContents(el);
        if(append) range.collapse(false);
        const selection=getSelection();
        selection.removeAllRanges();
        selection.addRange(range);
        if(!document.execCommand(value ? 'insertText' : 'delete',false,append ? '\n'+value : value))
          throw Error('text command failed');
        el.dispatchEvent(new Event('input',{bubbles:true}));
      }
      edit(title,a.title,'set title');
      edit(text,a.text,'set body');
      edit(text,a.append,'append body',true);
      step='close editor';
      close.click();
      await sleep(1500);
      return update ? {url,updated:true,matched} : {url,created:true,title:a.title??'',text:a.text};
    } catch(e) {
      return {url,error_code:'KEEP_DOM_ERROR',error:step+': '+e.message};
    }"#;

fn keep_script(write: bool, a: &V) -> String {
    let operation = if write {
        KEEP_WRITE
            .replace("/*cards*/", KEEP_CARD_SELECTOR)
            .replace("/*arguments*/", &a.to_string())
    } else {
        KEEP_READ.replace("/*cards*/", KEEP_CARD_SELECTOR)
    };
    KEEP.replace("/*operation*/", &operation)
}

fn keep(name: &str, a: &V, query: &str, limit: usize) -> Result<V> {
    let write = matches!(name, "keep.create" | "keep.update");
    let mut c = if let Ok(bin) = env::var("KEEP_BRIDGE_CMD") {
        let mut bridge = command(&bin);
        if write {
            bridge
                .env("KEEP_TOOL", name)
                .env("KEEP_ARGUMENTS", a.to_string());
        }
        bridge
    } else {
        let mut aside = command(&env::var("ASIDE_BIN").unwrap_or_else(|_| "aside".into()));
        aside
            .args(["repl", "--host", "local"])
            .arg(keep_script(write, a));
        aside
    };
    let out = execute(&mut c)?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let data = serde_json::from_str::<V>(&stdout).ok().or_else(|| {
        stdout
            .lines()
            .rev()
            .find_map(|line| serde_json::from_str(line).ok())
    });
    if data.as_ref().is_some_and(|v| {
        v["url"].as_str().is_some_and(|u| {
            !url::Url::parse(u).is_ok_and(|url| url.host_str() == Some("keep.google.com"))
        }) || v["error_code"] == "KEEP_AUTH_REQUIRED"
    }) || (data.is_none() && stdout.contains("accounts.google.com"))
        || String::from_utf8_lossy(&out.stderr).contains("accounts.google.com")
    {
        return Err(KEEP_AUTH);
    }
    if let Some(code) = data.as_ref().and_then(|v| v["error_code"].as_str()) {
        let fallback = match code {
            "NOT_FOUND" => ("NOT_FOUND", Cow::Borrowed("No matching Keep note.")),
            "AMBIGUOUS_MATCH" => (
                "AMBIGUOUS_MATCH",
                Cow::Borrowed("Multiple Keep notes matched query."),
            ),
            "KEEP_DOM_ERROR" => ("KEEP_DOM_ERROR", Cow::Borrowed("Keep editor failed.")),
            _ => UPSTREAM,
        };
        return Err(detailed(
            fallback,
            data.as_ref().and_then(error_text).unwrap_or_default(),
            &[],
        ));
    }
    if !out.status.success() || data.is_none() {
        return Err(cli_failure(&out, data.as_ref()));
    }
    let data = data.ok_or(UPSTREAM)?;
    if write {
        let flag = if name == "keep.create" {
            "created"
        } else {
            "updated"
        };
        return if data[flag] == true && data.get("error").is_none() {
            Ok(data)
        } else {
            Err(cli_failure(&out, Some(&data)))
        };
    }
    let rows = data
        .get("items")
        .or_else(|| data.get("notes"))
        .unwrap_or(&data)
        .as_array()
        .ok_or(UPSTREAM)?;
    let items: Vec<_> = rows
        .iter()
        .filter(|row| {
            query.is_empty() || matches(row, &["title", "text", "body", "content"], query)
        })
        .take(limit)
        .collect();
    Ok(json!({"items":items}))
}

pub fn run(name: &str, a: &V, limit: usize) -> Result<V> {
    let mut params = json!({"tasklist":a["tasklist_id"]});
    let q = a["query"].as_str().unwrap_or_default().to_lowercase();
    match name {
        "tasks.lists" => collect_pages(
            |p| gws("tasklists", "list", p, None),
            json!({"maxResults":50}),
            None,
            true,
            |_| true,
        ),
        "tasks.list" => {
            params["maxResults"] = json!(limit);
            params["showCompleted"] = a["show_completed"].clone();
            if a["show_completed"] == true {
                params["showHidden"] = json!(true);
            }
            collect_pages(
                |p| gws("tasks", "list", p, None),
                params,
                Some(limit),
                true,
                |_| true,
            )
        }
        "tasks.search" => search_tasks(params, &q, limit),
        "tasks.create" | "tasks.update" => {
            let mut body = json!({});
            for k in ["title", "notes", "due", "status"] {
                if let Some(v) = a.get(k) {
                    body[k] = v.clone();
                }
            }
            if name == "tasks.update" {
                params["task"] = a["task_id"].clone();
                gws("tasks", "patch", &params, Some(body))
            } else {
                gws("tasks", "insert", &params, Some(body))
            }
        }
        "tasks.delete" => {
            params["task"] = a["task_id"].clone();
            gws("tasks", "delete", &params, None)
        }
        "tasks.complete" => {
            params["task"] = a["task_id"].clone();
            let status = if a["completed"] == true {
                "completed"
            } else {
                "needsAction"
            };
            gws("tasks", "patch", &params, Some(json!({"status":status})))
        }
        _ => keep(name, a, &q, limit),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleeping_cli_times_out() {
        if env::var_os("JOONS_PIM_SLEEP_FIXTURE").is_some() {
            std::thread::sleep(Duration::from_secs(2));
            return;
        }
        let mut child = command(env::current_exe().unwrap().to_str().unwrap());
        child
            .arg("sleeping_cli_times_out")
            .env("JOONS_PIM_SLEEP_FIXTURE", "1");
        let err = execute_with_timeout(&mut child, Duration::from_millis(100)).unwrap_err();
        assert_eq!(err.0, "UPSTREAM_TIMEOUT");
    }

    #[test]
    fn keep_scripts_share_card_selector_and_drop_prequery() {
        let expected_query = format!("document.querySelectorAll('{KEEP_CARD_SELECTOR}')");
        assert!(!KEEP.contains("querySelectorAll"));
        assert!(KEEP_CARD_SELECTOR.contains(r#"[role="listitem"][data-id]"#));
        let read = keep_script(false, &json!({}));
        assert!(read.contains(&expected_query));
        assert!(read.contains("'id:'+id : 'text:'+text"));
        let write = keep_script(true, &json!({"query":"x","text":"/*cards*/"}));
        let (before_else, after_else) = write.split_once("}else{").unwrap();
        assert!(before_else.contains(r#""text":"/*cards*/""#));
        assert!(before_else.contains(&expected_query));
        assert!(!after_else.contains(&expected_query));
    }

    #[test]
    fn collect_pages_paginates_guards_cycles_and_reports_truncation() {
        let mut calls = 0;
        let out = collect_pages(
            |p| {
                calls += 1;
                if calls == 1 {
                    let items: Vec<_> = (0..30).map(|i| json!({"id":i})).collect();
                    Ok(json!({"items":items,"nextPageToken":"p2"}))
                } else {
                    assert_eq!(p["pageToken"], "p2");
                    let items: Vec<_> = (30..65).map(|i| json!({"id":i})).collect();
                    Ok(json!({"items":items}))
                }
            },
            json!({"maxResults":50}),
            Some(50),
            true,
            |_| true,
        )
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(out["items"].as_array().unwrap().len(), 50);
        assert_eq!(out["truncated"], true);
        assert!(out.get("nextPageToken").is_none());

        let mut page = 0;
        let err = collect_pages(
            |_| {
                page += 1;
                let token = if page == 1 { "a" } else if page == 2 { "b" } else { "a" };
                Ok(json!({"items":[{"id":page}],"nextPageToken":token}))
            },
            json!({}),
            None,
            true,
            |_| true,
        )
        .unwrap_err();
        assert_eq!(err.0, "UPSTREAM_ERROR");

        let mut page = 0;
        let capped = collect_pages(
            |_| {
                page += 1;
                Ok(json!({"items":[{"id":page}],"nextPageToken":format!("t{page}")}))
            },
            json!({}),
            None,
            true,
            |_| true,
        )
        .unwrap();
        assert_eq!(page, MAX_PAGES);
        assert_eq!(capped["items"].as_array().unwrap().len(), MAX_PAGES);
        assert_eq!(capped["truncated"], true);
        assert!(capped.get("nextPageToken").is_none());

        let exact = collect_pages(
            |_| Ok(json!({"items":[{"id":1},{"id":2}]})),
            json!({}),
            Some(2),
            false,
            |_| true,
        )
        .unwrap();
        assert_eq!(exact["items"].as_array().unwrap().len(), 2);
        assert!(exact.get("truncated").is_none());
    }

    #[test]
    fn keep_read_skips_hidden_cards() {
        let script = keep_script(false, &json!({}));
        assert!(script.contains("typeof n.getClientRects==='function' && n.getClientRects().length===0"));
        assert!(script.contains("typeof getComputedStyle==='function'"));
        assert!(script.contains("s.display==='none'"));
        assert!(script.contains("s.visibility==='hidden'"));
    }

    #[test]
    fn keep_write_guards_zero_one_and_multiple_matches() {
        let script = keep_script(true, &json!({"query":"invoice","text":"updated"}));
        assert!(script.contains("if(cards.length===0) return {url,error_code:'NOT_FOUND'"));
        assert!(script.contains("if(cards.length>1) return {url,error_code:'AMBIGUOUS_MATCH'"));
        assert!(script.contains("raw.some(o=>o!==n && o.contains(n))"));
        assert!(script.contains("seen.has('id:'+id)"));
    }
}
