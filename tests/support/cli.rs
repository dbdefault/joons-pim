fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if let Ok(e) = std::env::var("MOCK_ERROR") {
        eprintln!("{e} private-diagnostic");
        std::process::exit(1);
    }
    if args.is_empty() || args[0] == "repl" {
        if let Ok(data) = std::env::var("MOCK_KEEP") {
            assert_eq!(std::env::var("KEEP_TOOL").unwrap(),"keep.update");
            println!("{data}");
            return;
        }
        if !args.is_empty() {
            assert_eq!(args[1], "--host");
            assert_eq!(args[2], "local");
            assert!(args[3].contains("https://keep.google.com/u/0/"));
            if let Some((_,script)) = args[3].split_once("const a=") {
                let input = script.split_once(";\n").unwrap().0;
                let flag = if input.contains("\"query\":") { "updated" } else { "created" };
                println!(r#"{{"url":"https://keep.google.com/u/0/","{flag}":true,"input":{input}}}"#);
                return;
            }
        }
        println!("{}", r#"{"items":[{"text":"first"},{"title":"SECOND"}]}"#);
        println!("[ok | 10ms]");
        return;
    }
    assert_eq!(args[0], "tasks");
    assert_eq!(args[3], "--params");
    if args[2] == "delete" {
        assert_eq!(args.len(),5);
        assert_eq!(args[4],r#"{"task":"t","tasklist":"@default"}"#);
        return;
    }
    if args[4].contains("pageToken") {
        println!("{}", r#"{"items":[{"title":"ABC"}]}"#);
        return;
    }
    let body = if args.len() == 7 {
        assert_eq!(args[5], "--json");
        &args[6]
    } else {
        "null"
    };
    println!(
        r#"{{"resource":"{}","action":"{}","params":{},"body":{},"items":[{{"notes":"aBc"}},{{"title":"other"}}],"nextPageToken":"more"}}"#,
        args[1], args[2], args[4], body
    );
}
