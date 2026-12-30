use super::{Cow, MISSING, Result, UPSTREAM, V, command, detailed, env, error_text, json};
use std::process::{Command, Output};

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
    c.output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            MISSING
        } else {
            UPSTREAM
        }
    })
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

fn search_tasks(mut params: V, q: &str, limit: usize) -> Result<V> {
    let mut items = Vec::new();
    params["maxResults"] = json!(100);
    params["showCompleted"] = json!(true);
    params["showHidden"] = json!(true);
    let mut seen = std::collections::HashSet::new();
    loop {
        let page = gws("tasks", "list", &params, None)?;
        if let Some(rows) = page.get("items") {
            for row in rows.as_array().ok_or(UPSTREAM)? {
                if matches(row, &["title", "notes"], q) {
                    items.push(row.clone());
                }
                if items.len() == limit {
                    return Ok(json!({"items":items}));
                }
            }
        }
        let Some(next) = page["nextPageToken"].as_str().filter(|s| !s.is_empty()) else {
            break;
        };
        if !seen.insert(next.to_owned()) {
            return Err(UPSTREAM);
        }
        params["pageToken"] = json!(next);
    }
    Ok(json!({"items":items}))
}

const KEEP: &str = r#"const t=await openTab('https://keep.google.com/u/0/');
try {
  await sleep(3000);
  const result=await t.evaluate(async ()=>{
    const url=location.href;
    if(location.hostname!=='keep.google.com') return {url};
    const nodes=document.querySelectorAll('.IZ65Hb-n0tgWb, [role="listitem"][data-id], [role="main"] [role="listitem"]');
    /*operation*/
  });
  console.log(JSON.stringify(result));
} finally {await closeTab(t);}"#;

const KEEP_READ: &str = r#"const seen=new Set();
    const items=[];
    for(const n of nodes){
      const text=(n.innerText||'').trim();
      if(!text || text==='메모 작성…' || text==='Take a note…' || seen.has(text)) continue;
      seen.add(text);
      const lines=text.split(/\n+/);
      items.push({id:n.getAttribute('data-id')||null, title:lines[0]||'', text});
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
        const card=[...document.querySelectorAll('.IZ65Hb-n0tgWb')].find(n=>
          visible(n) && (n.innerText||'').toLowerCase().includes(q));
        if(!card) return {url,error_code:'NOT_FOUND',error:'Matching Keep note card not found'};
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
        let operation = if write {
            KEEP_WRITE.replace("/*arguments*/", &a.to_string())
        } else {
            KEEP_READ.to_owned()
        };
        aside
            .args(["repl", "--host", "local"])
            .arg(KEEP.replace("/*operation*/", &operation));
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
        "tasks.lists" => gws("tasklists", "list", &json!({"maxResults":50}), None),
        "tasks.list" => {
            params["maxResults"] = json!(limit);
            params["showCompleted"] = a["show_completed"].clone();
            if a["show_completed"] == true {
                params["showHidden"] = json!(true);
            }
            gws("tasks", "list", &params, None)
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
