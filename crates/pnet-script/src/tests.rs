use super::*;

#[derive(Default)]
struct TestHost {
    logs: Vec<(String, Level, String)>,
    calls: Vec<(String, String, Vec<Value>)>,
    sent: Vec<(String, String, i64, Vec<Value>)>,
    commands: Vec<(String, String, bool)>,
}

impl TestHost {
    fn info(&self) -> Vec<String> {
        self.logs
            .iter()
            .filter(|(_, level, _)| *level == Level::Info)
            .map(|(resource, _, text)| format!("{resource}: {text}"))
            .collect()
    }
    fn errors(&self) -> Vec<String> {
        self.logs
            .iter()
            .filter(|(_, level, _)| *level == Level::Error)
            .map(|(resource, _, text)| format!("{resource}: {text}"))
            .collect()
    }
    fn has_info(&self, needle: &str) -> bool {
        self.info().iter().any(|line| line.contains(needle))
    }
}

impl Host for TestHost {
    fn log(&mut self, resource: &str, level: Level, message: &str) {
        self.logs.push((resource.to_string(), level, message.to_string()));
    }
    fn call(&mut self, resource: &str, function: &str, args: &[Value]) -> Result<Value, String> {
        self.calls.push((resource.to_string(), function.to_string(), args.to_vec()));
        match function {
            "getPlayers" => Ok(serde_json::json!([
                {"id": 1, "name": "Alpha", "admin": true},
                {"id": 2, "name": "Beta", "admin": false}
            ])),
            "getPlayerName" => Ok(Value::String(match args.first().and_then(Value::as_u64) {
                Some(1) => "Alpha".into(),
                Some(2) => "Beta".into(),
                _ => String::new(),
            })),
            "fail" => Err("host said no".into()),
            _ => Ok(Value::Null),
        }
    }
    fn send_net(&mut self, resource: &str, event: &str, target: i64, args: Vec<Value>) {
        self.sent.push((resource.to_string(), event.to_string(), target, args));
    }
    fn command_registered(&mut self, resource: &str, name: &str, restricted: bool) {
        self.commands.push((resource.to_string(), name.to_string(), restricted));
    }
}

fn server() -> Runtime {
    Runtime::new(Side::Server, &["getPlayers", "getPlayerName", "fail"], Duration::from_millis(250))
}

#[test]
fn lua_and_js_resources_start_and_see_each_others_events() {
    let mut host = TestHost::default();
    let mut rt = server();
    rt.start(
        &mut host,
        "luares",
        &[ScriptFile::new(
            "server.lua",
            r#"
            on("onResourceStart", function(name) print("lua saw start of " .. name) end)
            on("ping", function(a, b) print("lua ping " .. a .. " " .. tostring(b)) emit("pong", a + 1) end)
            "#,
        )],
    )
    .expect("lua start");
    rt.start(
        &mut host,
        "jsres",
        &[ScriptFile::new(
            "server.js",
            r#"
            on("onResourceStart", (name) => console.log("js saw start of " + name));
            on("pong", (n) => console.log("js pong " + n));
            "#,
        )],
    )
    .expect("js start");
    assert!(host.has_info("lua saw start of luares"), "{:?}", host.info());
    assert!(host.has_info("lua saw start of jsres"), "{:?}", host.info());
    assert!(host.has_info("js saw start of jsres"), "{:?}", host.info());
    assert!(rt.emit(&mut host, "ping", &[Value::from(41), Value::Bool(true)]));
    assert!(host.has_info("lua ping 41 true"), "{:?}", host.info());
    assert!(host.has_info("js pong 42"), "{:?}", host.info());
    assert!(host.errors().is_empty(), "{:?}", host.errors());
}

#[test]
fn a_handler_returning_false_cancels_a_host_event() {
    let mut host = TestHost::default();
    let mut rt = server();
    rt.start(
        &mut host,
        "filter",
        &[ScriptFile::new(
            "f.js",
            r#"on("chatMessage", (id, name, text) => text.indexOf("badword") < 0);"#,
        )],
    )
    .unwrap();
    rt.start(
        &mut host,
        "logger",
        &[ScriptFile::new("l.lua", r#"on("chatMessage", function(id, name, text) print(name .. ": " .. text) end)"#)],
    )
    .unwrap();
    let ok = rt.emit(&mut host, "chatMessage", &[Value::from(1), Value::from("Alpha"), Value::from("hello")]);
    assert!(ok);
    let blocked = rt.emit(&mut host, "chatMessage", &[Value::from(1), Value::from("Alpha"), Value::from("a badword")]);
    assert!(!blocked);
    assert!(host.has_info("Alpha: hello"));
    assert!(host.has_info("Alpha: a badword"), "every handler still runs");
}

#[test]
fn net_events_carry_the_source_and_emit_client_reaches_the_host() {
    let mut host = TestHost::default();
    let mut rt = server();
    rt.start(
        &mut host,
        "net",
        &[
            ScriptFile::new(
                "a.lua",
                r#"onNet("hello", function(source, text, n)
                    print("lua from " .. source .. ": " .. text .. " " .. n)
                    emitClient("welcome", source, "hi " .. getPlayerName(source), {n = n})
                end)"#,
            ),
            ScriptFile::new(
                "b.js",
                r#"onNet("hello", (source, text) => emitClient("everyone", -1, text.toUpperCase()));"#,
            ),
        ],
    )
    .unwrap();
    rt.net(&mut host, "hello", Some(2), vec![Value::from("yo"), Value::from(7)]);
    assert!(host.has_info("lua from 2: yo 7"), "{:?} {:?}", host.info(), host.errors());
    assert_eq!(host.sent.len(), 2, "{:?}", host.sent);
    assert_eq!(host.sent[0].1, "welcome");
    assert_eq!(host.sent[0].2, 2);
    assert_eq!(host.sent[0].3[0], Value::from("hi Beta"));
    assert_eq!(host.sent[0].3[1], serde_json::json!({"n": 7}));
    assert_eq!(host.sent[1], ("net".into(), "everyone".into(), -1, vec![Value::from("YO")]));
}

#[test]
fn client_scripts_use_emit_server() {
    let mut host = TestHost::default();
    let mut rt = Runtime::new(Side::Client, &["notify"], Duration::from_millis(50));
    rt.start(
        &mut host,
        "c",
        &[
            ScriptFile::new("c.lua", r#"onNet("welcome", function(text) notify(text) emitServer("thanks", 1, 2) end)"#),
            ScriptFile::new("c.js", r#"onNet("welcome", (text) => emitServer("thanks-js", text.length));"#),
        ],
    )
    .unwrap();
    rt.net(&mut host, "welcome", None, vec![Value::from("hi")]);
    assert_eq!(host.calls.iter().filter(|c| c.1 == "notify").count(), 1);
    assert_eq!(host.sent[0], ("c".into(), "thanks".into(), 0, vec![Value::from(1), Value::from(2)]));
    assert_eq!(host.sent[1], ("c".into(), "thanks-js".into(), 0, vec![Value::from(2)]));
    // A client script cannot call the server-only function.
    rt.start(&mut host, "bad", &[ScriptFile::new("x.lua", "emitClient('x', -1)")]).unwrap_err();
}

#[test]
fn commands_get_source_words_and_raw_text() {
    let mut host = TestHost::default();
    let mut rt = server();
    rt.start(
        &mut host,
        "cmds",
        &[
            ScriptFile::new(
                "c.lua",
                r#"registerCommand("heal", function(source, args, raw) print("heal " .. source .. " " .. args[1] .. " [" .. raw .. "]") end, true)"#,
            ),
            ScriptFile::new(
                "c.js",
                r#"registerCommand("dice", (source, args) => console.log("dice " + source + " " + args.length));"#,
            ),
        ],
    )
    .unwrap();
    assert_eq!(host.commands, vec![("cmds".into(), "heal".into(), true), ("cmds".into(), "dice".into(), false)]);
    assert!(rt.command("heal").unwrap().restricted);
    assert!(rt.run_command(&mut host, 3, "heal", "/heal 50"));
    assert!(rt.run_command(&mut host, 4, "dice", "/dice"));
    assert!(!rt.run_command(&mut host, 4, "nope", "/nope"));
    assert!(host.has_info("heal 3 50 [/heal 50]"), "{:?}", host.info());
    assert!(host.has_info("dice 4 0"), "{:?}", host.info());
    rt.stop(&mut host, "cmds");
    assert!(rt.command("heal").is_none());
}

#[test]
fn timers_fire_repeat_and_clear() {
    let mut host = TestHost::default();
    let mut rt = server();
    rt.start(
        &mut host,
        "t",
        &[
            ScriptFile::new(
                "t.lua",
                r#"
                count = 0
                setTimeout(function() print("lua once") end, 0)
                local id
                id = setInterval(function() count = count + 1; print("lua tick " .. count); if count == 3 then clearTimer(id) end end, 1)
                "#,
            ),
            ScriptFile::new("t.js", r#"let n = 0; const id = setInterval(() => { n++; if (n === 2) { clearInterval(id); console.log("js done"); } }, 1);"#),
        ],
    )
    .unwrap();
    for _ in 0..20 {
        std::thread::sleep(Duration::from_millis(3));
        rt.tick(&mut host);
    }
    let info = host.info();
    assert_eq!(info.iter().filter(|l| l.contains("lua once")).count(), 1, "{info:?}");
    assert_eq!(info.iter().filter(|l| l.contains("lua tick")).count(), 3, "{info:?}");
    assert_eq!(info.iter().filter(|l| l.contains("js done")).count(), 1, "{info:?}");
}

#[test]
fn host_functions_return_json_to_both_languages() {
    let mut host = TestHost::default();
    let mut rt = server();
    rt.start(
        &mut host,
        "h",
        &[
            ScriptFile::new(
                "h.lua",
                r#"local players = getPlayers(); print("lua players " .. #players .. " " .. players[2].name .. " " .. tostring(players[1].admin))
                   local ok, err = pcall(fail); print("lua fail " .. tostring(ok) .. " " .. tostring(err):match("host said no"))"#,
            ),
            ScriptFile::new(
                "h.js",
                r#"const p = getPlayers(); console.log("js players " + p.length + " " + p[0].name);
                   try { fail(); } catch (e) { console.log("js fail " + String(e).includes("host said no")); }
                   console.log("js resource " + getResourceName());"#,
            ),
        ],
    )
    .unwrap();
    assert!(host.has_info("lua players 2 Beta true"), "{:?} {:?}", host.info(), host.errors());
    assert!(host.has_info("lua fail false host said no"), "{:?}", host.info());
    assert!(host.has_info("js players 2 Alpha"), "{:?}", host.info());
    assert!(host.has_info("js fail true"), "{:?}", host.info());
    assert!(host.has_info("js resource h"), "{:?}", host.info());
}

#[test]
fn errors_are_logged_and_other_handlers_still_run() {
    let mut host = TestHost::default();
    let mut rt = server();
    rt.start(
        &mut host,
        "e",
        &[
            ScriptFile::new("e.lua", r#"on("x", function() error("lua boom") end) on("x", function() print("lua after") end)"#),
            ScriptFile::new("e.js", r#"on("x", () => { throw new Error("js boom"); }); on("x", () => console.log("js after"));"#),
        ],
    )
    .unwrap();
    rt.emit(&mut host, "x", &[]);
    assert!(host.has_info("lua after"));
    assert!(host.has_info("js after"));
    let errors = host.errors().join("\n");
    assert!(errors.contains("lua boom"), "{errors}");
    assert!(errors.contains("js boom"), "{errors}");
    // A syntax error fails the start and names the file.
    let error = rt.start(&mut host, "broken", &[ScriptFile::new("bad.lua", "function (")]).unwrap_err();
    assert!(error.contains("bad.lua"), "{error}");
    let error = rt.start(&mut host, "broken2", &[ScriptFile::new("bad.js", "function (")]).unwrap_err();
    assert!(error.contains("bad.js"), "{error}");
    assert!(!rt.is_running("broken") && !rt.is_running("broken2"));
}

#[test]
fn endless_loops_are_stopped() {
    let mut host = TestHost::default();
    let mut rt = server();
    rt.start(
        &mut host,
        "loop",
        &[
            ScriptFile::new("l.lua", r#"on("spin", function() while true do end end) on("spin", function() print("lua still alive") end)"#),
            ScriptFile::new("l.js", r#"on("spin", () => { for (;;) {} }); on("after", () => console.log("js still alive"));"#),
        ],
    )
    .unwrap();
    let started = Instant::now();
    rt.emit(&mut host, "spin", &[]);
    assert!(started.elapsed() < Duration::from_secs(30));
    assert!(host.has_info("lua still alive"));
    let errors = host.errors().join("\n");
    assert!(errors.contains("time budget"), "{errors}");
    assert!(errors.to_lowercase().contains("loop"), "{errors}");
    // The JavaScript context still works for the next event.
    rt.emit(&mut host, "after", &[]);
    assert!(host.has_info("js still alive"));
}

#[test]
fn lua_has_no_files_or_processes() {
    let mut host = TestHost::default();
    let mut rt = server();
    rt.start(
        &mut host,
        "sandbox",
        &[ScriptFile::new(
            "s.lua",
            r#"print("io " .. tostring(io) .. " os " .. tostring(os) .. " require " .. tostring(require) .. " dofile " .. tostring(dofile) .. " package " .. tostring(package))"#,
        )],
    )
    .unwrap();
    assert!(host.has_info("io nil os nil require nil dofile nil package nil"), "{:?}", host.info());
}

#[test]
fn stopping_a_resource_runs_its_stop_handler_and_drops_it() {
    let mut host = TestHost::default();
    let mut rt = server();
    rt.start(
        &mut host,
        "s",
        &[ScriptFile::new("s.js", r#"on("onResourceStop", (n) => console.log("stopping " + n)); on("y", () => console.log("y"));"#)],
    )
    .unwrap();
    assert!(rt.stop(&mut host, "s"));
    assert!(host.has_info("stopping s"));
    rt.emit(&mut host, "y", &[]);
    assert!(!host.has_info("s: y"));
    assert!(!rt.stop(&mut host, "s"));
}

#[test]
fn oversized_arguments_are_refused() {
    let mut host = TestHost::default();
    let mut rt = server();
    rt.start(
        &mut host,
        "big",
        &[ScriptFile::new(
            "b.lua",
            r#"local ok, err = pcall(emitClient, "x", -1, string.rep("a", 20000)) print("big " .. tostring(ok))"#,
        )],
    )
    .unwrap();
    assert!(host.has_info("big false"), "{:?}", host.info());
    assert!(host.sent.is_empty());
}

// ---- ui -------------------------------------------------------------------

const UI_LUA: &str = r#"
    local clicks = 0
    local shop = ui.open({ id = "shop", title = "Guns", focus = true, onClose = function() print("lua closed") end, children = {
        "Hello",
        false,
        { type = "row", children = {
            { type = "button", text = "Buy", onClick = function() clicks = clicks + 1 print("lua clicks " .. clicks) end } } },
        { type = "slider", id = "ammo", max = 50, onChange = function(v) print("lua ammo " .. v) end },
    } })
    shop:set("ammo", { value = 7, onChange = function(v) print("lua new ammo " .. v) end })
    shop:set({ title = "More guns" })
    shop:on("ammo", "submit", function(v) print("lua submit " .. tostring(v)) end)
"#;
const UI_JS: &str = r#"
    let clicks = 0;
    const shop = ui.open({ id: "shop", title: "Guns", focus: true, onClose: () => print("js closed"), children: [
        "Hello",
        false,
        { type: "row", children: [{ type: "button", text: "Buy", onClick: () => print("js clicks " + ++clicks) }] },
        { type: "slider", id: "ammo", max: 50, onChange: (v) => print("js ammo " + v) },
    ] });
    shop.set("ammo", { value: 7, onChange: (v) => print("js new ammo " + v) });
    shop.set({ title: "More guns" });
    shop.on("ammo", "submit", (v) => print("js submit " + v));
"#;

fn ui_event(rt: &mut Runtime, host: &mut TestHost, args: Value) {
    let Value::Array(args) = args else { panic!("args") };
    rt.emit(host, "leonida:ui", &args);
}

#[test]
fn a_client_panel_goes_out_as_data_and_its_functions_run_on_events() {
    for (language, file, source) in [("lua", "client/a.lua", UI_LUA), ("js", "client/a.js", UI_JS)] {
        let mut host = TestHost::default();
        let mut rt = Runtime::new(Side::Client, &["__ui"], Duration::from_millis(250));
        rt.start(&mut host, "guns", &[ScriptFile::new(file, source)]).expect("start");
        assert!(host.errors().is_empty(), "{language}: {:?}", host.errors());
        let calls: Vec<Vec<Value>> = host.calls.iter().filter(|c| c.1 == "__ui").map(|c| c.2.clone()).collect();
        assert_eq!(
            calls,
            vec![
                vec![
                    serde_json::json!("open"),
                    serde_json::json!("shop"),
                    serde_json::json!(""),
                    serde_json::json!({"id": "shop", "title": "Guns", "focus": true, "children": [
                        "Hello",
                        {"type": "row", "children": [{"type": "button", "text": "Buy", "id": "#1"}]},
                        {"type": "slider", "id": "ammo", "max": 50}
                    ]}),
                ],
                vec![serde_json::json!("set"), serde_json::json!("shop"), serde_json::json!("ammo"), serde_json::json!({"value": 7})],
                vec![serde_json::json!("set"), serde_json::json!("shop"), serde_json::json!(""), serde_json::json!({"title": "More guns"})],
            ],
            "{language}"
        );
        ui_event(&mut rt, &mut host, serde_json::json!(["guns", "shop", "#1", "click", null]));
        ui_event(&mut rt, &mut host, serde_json::json!(["guns", "shop", "#1", "click", null]));
        ui_event(&mut rt, &mut host, serde_json::json!(["guns", "shop", "ammo", "change", 12]));
        ui_event(&mut rt, &mut host, serde_json::json!(["guns", "shop", "ammo", "submit", 13]));
        ui_event(&mut rt, &mut host, serde_json::json!(["other", "shop", "#1", "click", null]));
        ui_event(&mut rt, &mut host, serde_json::json!(["guns", "shop", "nobody", "click", null]));
        ui_event(&mut rt, &mut host, serde_json::json!(["guns", "shop", "", "close", null]));
        ui_event(&mut rt, &mut host, serde_json::json!(["guns", "shop", "#1", "click", null]));
        let said: Vec<String> = host.info().into_iter().filter(|l| l.contains(&format!("guns: {language}"))).collect();
        let want: Vec<String> = ["clicks 1", "clicks 2", "new ammo 12", "submit 13", "closed"]
            .iter()
            .map(|w| format!("guns: {language} {w}"))
            .collect();
        assert_eq!(said, want);
        assert!(host.errors().is_empty(), "{:?}", host.errors());
    }
}

#[test]
fn a_server_panel_names_the_player_and_hears_who_did_it() {
    let lua = r#"
        local menu = ui.open(4, { id = "menu", children = { { type = "input", id = "name", onSubmit = function(source, value)
            print("lua " .. source .. " says " .. value) ui.close(source, "menu") end } } })
        menu:set("name", { placeholder = "Your name" })
        on("over", function() ui.closeAll(-1) end)
    "#;
    let js = r#"
        const menu = ui.open(4, { id: "menu", children: [{ type: "input", id: "name", onSubmit: (source, value) => {
            print("js " + source + " says " + value); ui.close(source, "menu"); } }] });
        menu.set("name", { placeholder: "Your name" });
        on("over", () => ui.closeAll(-1));
    "#;
    for (language, file, source) in [("lua", "a.lua", lua), ("js", "a.js", js)] {
        let mut host = TestHost::default();
        let mut rt = Runtime::new(Side::Server, &["__ui"], Duration::from_millis(250));
        rt.start(&mut host, "menu", &[ScriptFile::new(file, source)]).expect("start");
        // From somebody it was never opened for: not heard.
        for who in [9, 4] {
            rt.net(&mut host, "leonida:ui", Some(who), vec!["menu".into(), "menu".into(), "name".into(), "submit".into(), "Vee".into()]);
        }
        rt.emit(&mut host, "over", &[]);
        assert!(host.errors().is_empty(), "{language}: {:?}", host.errors());
        assert!(host.has_info(&format!("{language} 4 says Vee")), "{:?}", host.info());
        assert!(!host.has_info(&format!("{language} 9 says")), "{:?}", host.info());
        let ops: Vec<String> = host
            .calls
            .iter()
            .filter(|c| c.1 == "__ui")
            .map(|c| format!("{} {} {} {}", c.2[0], c.2[1].as_str().unwrap(), c.2[2].as_str().unwrap(), c.2[3].as_str().unwrap()))
            .collect();
        assert_eq!(ops, ["4 open menu ", "4 set menu name", "4 close menu ", "-1 close  "], "{language}");
    }
}

#[test]
fn wrong_ui_calls_say_what_is_wrong() {
    for (file, source) in [
        ("a.lua", r#"
            print("1 " .. tostring(select(2, pcall(ui.open, 5))))
            print("2 " .. tostring(select(2, pcall(ui.open, { title = "x" }))))
            print("3 " .. tostring(select(2, pcall(ui.open, { id = "x", children = { { type = "button", onHover = print } } }))))
        "#),
        ("a.js", r#"
            const tell = (n, f) => { try { f(); } catch (e) { print(n + " " + e.message); } };
            tell(1, () => ui.open(5));
            tell(2, () => ui.open({ title: "x" }));
            tell(3, () => ui.open({ id: "x", children: [{ type: "button", onHover: print }] }));
        "#),
    ] {
        let mut host = TestHost::default();
        let mut rt = Runtime::new(Side::Client, &["__ui"], Duration::from_millis(250));
        rt.start(&mut host, "r", &[ScriptFile::new(file, source)]).expect("start");
        for needle in ["1 ", "ui.open expects a", "a panel needs an id", "onHover is a function"] {
            assert!(host.has_info(needle), "{file}: {needle:?} in {:?}", host.info());
        }
        assert!(host.calls.iter().all(|c| c.1 != "__ui"));
    }
}

#[test]
fn without_a_ui_host_there_is_no_ui() {
    let mut host = TestHost::default();
    let mut rt = server();
    rt.start(
        &mut host,
        "r",
        &[
            ScriptFile::new("a.lua", "print('lua ' .. type(ui) .. type(__ui))"),
            ScriptFile::new("a.js", "print('js ' + typeof ui + typeof __ui)"),
        ],
    )
    .expect("start");
    assert!(host.has_info("lua nilnil") && host.has_info("js undefinedundefined"), "{:?}", host.info());
}

/// Holds the keys `isKeyDown` reports.
struct KeyHost {
    inner: TestHost,
    down: Vec<i64>,
}
impl Host for KeyHost {
    fn log(&mut self, resource: &str, level: Level, message: &str) {
        self.inner.log(resource, level, message);
    }
    fn call(&mut self, _resource: &str, function: &str, args: &[Value]) -> Result<Value, String> {
        assert_eq!(function, "isKeyDown");
        Ok(Value::Bool(args[0].as_i64().is_some_and(|key| self.down.contains(&key))))
    }
    fn send_net(&mut self, _: &str, _: &str, _: i64, _: Vec<Value>) {}
}

#[test]
fn on_key_runs_once_per_press() {
    for (file, source) in [
        ("a.lua", r#"onKey("e", function() print("E") end) onKey("F5", function() print("F5") end) onKey(0x20, function() print("space") end)
            print(tostring(pcall(onKey, "NOKEY", print)))"#),
        ("a.js", r#"onKey("e", () => print("E")); onKey("F5", () => print("F5")); onKey(0x20, () => print("space"));
            try { onKey("NOKEY", print); } catch (e) { print("false"); }"#),
    ] {
        let mut host = KeyHost { inner: TestHost::default(), down: vec![0x45] };
        let mut rt = Runtime::new(Side::Client, &["isKeyDown"], Duration::from_millis(250));
        rt.start(&mut host, "r", &[ScriptFile::new(file, source)]).expect("start");
        assert!(host.inner.has_info("false"), "{file}: {:?}", host.inner.info());
        // E is held from before; then up, down for three frames, F5, and the space bar.
        for down in [vec![0x45], vec![], vec![0x45], vec![0x45], vec![0x45, 0x74], vec![0x20]] {
            host.down = down;
            rt.tick(&mut host);
        }
        let said: Vec<String> = host.inner.info().into_iter().filter(|l| ["r: E", "r: F5", "r: space"].contains(&l.as_str())).collect();
        assert_eq!(said, ["r: E", "r: F5", "r: space"], "{file}");
        assert!(host.inner.errors().is_empty(), "{:?}", host.inner.errors());
    }
}

#[test]
fn every_player_has_their_own_panel_on_the_server() {
    for (file, source) in [
        ("a.lua", r#"
            local function shop(who, word)
              local p
              p = ui.open(who, { id = "shop", onClose = function(player) print("close " .. player .. " " .. word) end,
                children = { { type = "button", id = "buy", onClick = function(player) p:set("buy", { text = word .. player }) end } } })
            end
            shop(5, "five") shop(6, "six")
            on("again", function() shop(-1, "all") end)
            on("one", function() shop(6, "own") end)"#),
        ("a.js", r#"
            const shop = (who, word) => {
              const p = ui.open(who, { id: "shop", onClose: (player) => print("close " + player + " " + word),
                children: [{ type: "button", id: "buy", onClick: (player) => p.set("buy", { text: word + player }) }] });
            };
            shop(5, "five"); shop(6, "six");
            on("again", () => shop(-1, "all"));
            on("one", () => shop(6, "own"));"#),
    ] {
        let mut host = TestHost::default();
        let mut rt = Runtime::new(Side::Server, &["__ui"], Duration::from_millis(250));
        rt.start(&mut host, "r", &[ScriptFile::new(file, source)]).expect("start");
        let ui = |rt: &mut Runtime, host: &mut TestHost, player: u64, node: &str, kind: &str| {
            host.calls.clear();
            rt.net(host, "leonida:ui", Some(player), vec![Value::from("r"), Value::from("shop"), Value::from(node), Value::from(kind), Value::Null]);
            let sets: Vec<(Value, Value)> =
                host.calls.iter().filter(|c| c.1 == "__ui" && c.2[1] == "set").map(|c| (c.2[0].clone(), c.2[4]["text"].clone())).collect();
            sets
        };
        // The second player's shop did not take the first one's place.
        assert_eq!(ui(&mut rt, &mut host, 5, "buy", "click"), [(Value::from(5), Value::from("five5"))], "{file}");
        assert_eq!(ui(&mut rt, &mut host, 6, "buy", "click"), [(Value::from(6), Value::from("six6"))], "{file}");
        // Closed by the player: its function runs once, and nothing is left of it.
        ui(&mut rt, &mut host, 5, "", "close");
        ui(&mut rt, &mut host, 5, "", "close");
        assert_eq!(host.info().iter().filter(|l| l.contains("close 5 five")).count(), 1, "{file}: {:?}", host.info());
        assert!(ui(&mut rt, &mut host, 5, "buy", "click").is_empty(), "{file}");
        // One for everybody replaces all of them; one for a player after that is theirs alone.
        rt.emit(&mut host, "again", &[]);
        assert_eq!(ui(&mut rt, &mut host, 5, "buy", "click"), [(Value::from(-1), Value::from("all5"))], "{file}");
        assert_eq!(ui(&mut rt, &mut host, 6, "buy", "click"), [(Value::from(-1), Value::from("all6"))], "{file}");
        rt.emit(&mut host, "one", &[]);
        assert_eq!(ui(&mut rt, &mut host, 6, "buy", "click"), [(Value::from(6), Value::from("own6"))], "{file}");
        // Who leaves takes theirs along: the next one with this id starts without them.
        rt.emit(&mut host, "playerDropped", &[Value::from(6), Value::from("Vee")]);
        assert_eq!(ui(&mut rt, &mut host, 6, "buy", "click"), [(Value::from(-1), Value::from("all6"))], "{file}");
        assert!(host.errors().is_empty(), "{:?}", host.errors());
    }
}

/// A server and one player's game, for the example resource `laps`.
struct Track {
    inner: TestHost,
    kvp: BTreeMap<String, Value>,
    at: [f64; 3],
    since: Instant,
    /// The board that `/laps` has opened.
    board: Value,
    /// What the player is called, and his account.
    who: (&'static str, Option<&'static str>),
}
impl Host for Track {
    fn log(&mut self, resource: &str, level: Level, message: &str) {
        self.inner.log(resource, level, message);
    }
    fn call(&mut self, resource: &str, function: &str, args: &[Value]) -> Result<Value, String> {
        let [x, y, z] = self.at;
        Ok(match function {
            "__maps" if args[0] == "list" => serde_json::json!([{"name": "ring", "title": "The Ring"}, {"name": "yard", "title": "The Yard"}]),
            // Four gates on a ring of 20 m, driven against the clock, and somewhere to begin.
            "__maps" if args[1] == "ring" => Value::Array(
                (0..4)
                    .flat_map(|i| {
                        let a = f64::from(i) * std::f64::consts::FRAC_PI_2;
                        [("l", 14.0), ("r", 26.0)].map(|(side, far)| serde_json::json!({"name": format!("time_{i}_{side}"), "vehicle": false, "x": a.cos() * far, "y": a.sin() * far, "z": 5, "heading": 0}))
                    })
                    .chain([serde_json::json!({"name": "start_0", "vehicle": true, "x": 20, "y": -5, "z": 5, "heading": 0})])
                    .collect(),
            ),
            "__maps" => serde_json::json!([]),
            "getLocalPlayer" => serde_json::json!({"id": 1, "name": "Alpha", "ped": "1:2", "position": {"x": x, "y": y, "z": z}, "health": 200, "dead": false}),
            "getTime" => serde_json::json!(self.since.elapsed().as_secs_f64() * 1000.0),
            "getPlayerName" => Value::from(self.who.0),
            "getPlayerAccount" => self.who.1.map_or(Value::Null, Value::from),
            "getPlayerPosition" => serde_json::json!({"x": x, "y": y, "z": z}),
            "kvpGet" => self.kvp.get(args[0].as_str().unwrap()).cloned().unwrap_or(Value::Null),
            "kvpSet" => {
                self.kvp.insert(args[0].as_str().unwrap().into(), args[1].clone());
                Value::Null
            }
            "__ui" => {
                if args.iter().any(|a| a["id"] == "board") {
                    self.board = args.iter().find(|a| a["id"] == "board").unwrap().clone();
                }
                self.inner.calls.push((resource.into(), function.into(), args.to_vec()));
                Value::Null
            }
            _ => return self.inner.call(resource, function, args),
        })
    }
    fn send_net(&mut self, resource: &str, event: &str, target: i64, args: Vec<Value>) {
        self.inner.send_net(resource, event, target, args);
    }
    fn command_registered(&mut self, resource: &str, name: &str, restricted: bool) {
        self.inner.command_registered(resource, name, restricted);
    }
}

#[test]
fn the_example_laps_measures_and_keeps_the_fastest() {
    let mut host = Track { inner: TestHost::default(), kvp: BTreeMap::new(), at: [20.0, -8.0, 5.0], since: Instant::now(), board: Value::Null, who: ("Alpha", Some("41")) };
    let functions = ["__maps", "__ui", "getPlayerName", "getPlayerAccount", "getPlayerPosition", "kvpGet", "kvpSet", "sendChat"];
    let mut server = Runtime::new(Side::Server, &functions, Duration::from_millis(250));
    let mut game = Runtime::new(Side::Client, &["__ui", "getLocalPlayer", "getTime", "notify"], Duration::from_millis(250));
    server.start(&mut host, "laps", &[ScriptFile::new("server.js", include_str!("../examples/laps/server.js"))]).expect("the server's script");
    game.start(&mut host, "laps", &[ScriptFile::new("client/laps.lua", include_str!("../examples/laps/client/laps.lua"))]).expect("the game's script");
    // What one sends, the other hears.
    fn talk(host: &mut Track, server: &mut Runtime, game: &mut Runtime) {
        while !host.inner.sent.is_empty() {
            for (_, event, target, args) in std::mem::take(&mut host.inner.sent) {
                if target == 0 { server.net(host, &event, Some(1), args) } else { game.net(host, &event, None, args) }
            }
        }
    }
    let texts = |host: &Track, id: &str| -> Vec<String> {
        host.inner.calls.iter().filter(|c| c.1 == "__ui" && c.2.iter().any(|a| a == id)).filter_map(|c| c.2.iter().find_map(|a| a["text"].as_str().map(str::to_string))).collect()
    };
    // Round the ring from an angle to another, in so many seconds, sixty pictures a second.
    let drive = |host: &mut Track, server: &mut Runtime, game: &mut Runtime, from: f64, to: f64, seconds: f64| {
        let begin = Instant::now();
        loop {
            let part = (begin.elapsed().as_secs_f64() / seconds).min(1.0);
            let a = from + (to - from) * part;
            host.at = [a.cos() * 20.0, a.sin() * 20.0, 5.6];
            game.tick(host);
            talk(host, server, game);
            if part >= 1.0 {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let round = std::f64::consts::TAU;
    let wrong = |host: &Track| host.inner.errors().first().cloned();
    talk(&mut host, &mut server, &mut game);
    server.emit(&mut host, "mapEntered", &[Value::from(1), Value::from("ring")]);
    talk(&mut host, &mut server, &mut game);
    // From before the line once round, and a little on: 1.2 s for a lap.
    drive(&mut host, &mut server, &mut game, -0.3, round + 0.3, 1.2 * (round + 0.6) / round);
    assert_eq!(wrong(&host), None);
    assert!(host.kvp.contains_key("laps:ring"), "{:?} {:?}", host.inner.info(), host.inner.calls.iter().rev().take(6).collect::<Vec<_>>());
    let first = host.kvp["laps:ring"][0]["ms"].as_i64().expect("a lap is kept");
    assert!((1150..1260).contains(&first), "{first} ms for 1.2 s");
    assert!(host.inner.calls.iter().any(|c| c.1 == "sendChat" && c.2[1].as_str().is_some_and(|t| t.contains("Alpha has driven The Ring in 0:01."))), "{:?}", host.inner.calls.iter().filter(|c| c.1 == "sendChat").collect::<Vec<_>>());
    assert!(texts(&host, "record").iter().any(|t| t.starts_with("0:01.")), "{:?}", texts(&host, "record"));
    // A slower one changes nothing, one with a short cut does not count.
    drive(&mut host, &mut server, &mut game, 0.3, round + 0.3, 1.6);
    assert_eq!(host.kvp["laps:ring"][0]["ms"].as_i64(), Some(first));
    drive(&mut host, &mut server, &mut game, 0.3, 2.0, 0.3);
    drive(&mut host, &mut server, &mut game, -0.4, 0.3, 0.2);
    assert!(host.inner.calls.iter().any(|c| c.1 == "notify" && c.2[0].as_str().is_some_and(|t| t.contains("missed a gate"))));
    assert_eq!(host.kvp["laps:ring"][0]["ms"].as_i64(), Some(first));
    // A game that makes one up is not believed: too fast for the way, or faster than the clock on the wall.
    for ms in [200, 700] {
        server.net(&mut host, "laps:lap", Some(1), vec![Value::from("ring"), Value::from(ms)]);
    }
    assert_eq!(host.kvp["laps:ring"][0]["ms"].as_i64(), Some(first));
    assert_eq!(host.inner.info().iter().filter(|l| l.contains("does not count")).count(), 2, "{:?}", host.inner.info());
    // The board, and home again.
    assert!(server.run_command(&mut host, 1, "laps", "/laps"));
    assert_eq!(host.board["title"], "The Ring");
    assert!(host.board.to_string().contains("1. Alpha"), "{}", host.board);
    server.emit(&mut host, "mapLeft", &[Value::from(1), Value::from("ring")]);
    talk(&mut host, &mut server, &mut game);
    server.net(&mut host, "laps:lap", Some(1), vec![Value::from("ring"), Value::from(1190)]);
    assert_eq!(host.kvp["laps:ring"][0]["ms"].as_i64(), Some(first), "he is not there any more");
    assert!(server.run_command(&mut host, 1, "laps", "/laps"));
    assert!(host.board.to_string().contains("The Ring") && host.board["title"] == "Lap times", "{}", host.board);

    // Whose lap it is says the account. He can be called something else, and somebody else what he was called.
    assert_eq!((&host.kvp["laps:ring"][0]["who"], &host.kvp["laps:ring"][0]["account"]), (&Value::from("Alpha"), &Value::from("41")));
    let mut own = |host: &mut Track, who: (&'static str, Option<&'static str>)| {
        host.who = who;
        host.inner.sent.clear();
        server.emit(host, "mapEntered", &[Value::from(1), Value::from("ring")]);
        let best = host.inner.sent.iter().find(|(_, event, ..)| event == "laps:best").expect("he hears of the best laps").3.clone();
        assert_eq!(best[1].as_i64(), host.kvp["laps:ring"][0]["ms"].as_i64());
        best[0].as_i64()
    };
    assert_eq!(own(&mut host, ("Alpha", Some("41"))), Some(first));
    assert_eq!(own(&mut host, ("Omega", Some("41"))), Some(first));
    assert_eq!(own(&mut host, ("Alpha", Some("42"))), None);
    assert_eq!(own(&mut host, ("Alpha", None)), None);
    // A lap that was kept before 0.6.1 has only the name.
    host.kvp.insert("laps:ring".into(), serde_json::json!([{ "who": "Alpha", "ms": 1500 }]));
    assert_eq!(own(&mut host, ("Alpha", Some("41"))), Some(1500));
    assert_eq!(own(&mut host, ("Omega", Some("41"))), None);
    assert_eq!(wrong(&host), None);
}
