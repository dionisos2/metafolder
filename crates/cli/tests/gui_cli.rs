//! End-to-end tests for `mf gui`: run the real `mf` binary against a stub
//! GUI HTTP server recording the requests it receives.

use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, RawQuery, State};
use axum::routing::{delete, get, post, put};
use axum::Json;
use serde_json::{json, Value as Json_};

// ── Stub GUI server ───────────────────────────────────────────────────────────

#[derive(Clone, Default)]
struct Recorded {
    requests: Arc<Mutex<Vec<(String, String, Json_)>>>,
}

impl Recorded {
    fn push(&self, method: &str, path: &str, body: Json_) {
        self.requests.lock().unwrap().push((method.into(), path.into(), body));
    }

    fn all(&self) -> Vec<(String, String, Json_)> {
        self.requests.lock().unwrap().clone()
    }
}

/// A stub GUI answering like the real `/gui/*` API, with configurable
/// input/prompt outcomes.
struct StubGui {
    url: String,
    recorded: Recorded,
}

fn start_stub(input_response: Json_, prompt_response: Json_) -> StubGui {
    let recorded = Recorded::default();
    let state = recorded.clone();
    let input_response = Arc::new(input_response);
    let prompt_response = Arc::new(prompt_response);

    let status = json!({
        "workspaces": [
            {"id": "ws-1", "name": "Workspace 1",
             "active_repo": "11111111111111111111111111111111"},
            {"id": "ws-2", "name": "Workspace 2", "active_repo": null}
        ],
        "layout": {
            "left":  {"workspace_id": "ws-1", "panel_type": "entry-list", "focused": true},
            "right": {"workspace_id": "ws-2", "panel_type": "file", "focused": false}
        },
        "daemon_connected": true,
        "input_wait_active": false
    });

    let app =
        axum::Router::new()
            .route(
                "/gui/status",
                get(move || {
                    let status = status.clone();
                    async move { Json(status) }
                }),
            )
            .route(
                "/gui/workspaces",
                post(|State(s): State<Recorded>, Json(body): Json<Json_>| async move {
                    s.push("POST", "/gui/workspaces", body);
                    Json(json!({"id": "ws-9"}))
                }),
            )
            .route(
                "/gui/workspaces/{id}",
                delete(|State(s): State<Recorded>, Path(id): Path<String>| async move {
                    s.push("DELETE", &format!("/gui/workspaces/{id}"), Json_::Null);
                    axum::http::StatusCode::NO_CONTENT
                }),
            )
            .route(
                "/gui/layout",
                get(|| async { Json(json!({"left": "ws-1", "right": null})) }).put(
                    |State(s): State<Recorded>, Json(body): Json<Json_>| async move {
                        s.push("PUT", "/gui/layout", body);
                        Json(json!({}))
                    },
                ),
            )
            .route(
                "/gui/panels/{slot}/view",
                put(
                    |State(s): State<Recorded>,
                     Path(slot): Path<String>,
                     Json(body): Json<Json_>| async move {
                        s.push("PUT", &format!("/gui/panels/{slot}/view"), body);
                        Json(json!({}))
                    },
                )
                .get(|Path(slot): Path<String>| async move {
                    Json(json!({"type": "entry-list", "status": "ready", "slot": slot}))
                }),
            )
            .route(
                "/gui/message",
                post(
                    |State(s): State<Recorded>,
                     Query(q): Query<std::collections::HashMap<String, String>>,
                     RawQuery(_): RawQuery,
                     Json(body): Json<Json_>| async move {
                        let suffix = q
                            .get("workspace_id")
                            .map(|w| format!("?workspace_id={w}"))
                            .unwrap_or_default();
                        s.push("POST", &format!("/gui/message{suffix}"), body);
                        Json(json!({}))
                    },
                ),
            )
            .route(
                "/gui/input",
                post(move |State(s): State<Recorded>, Json(body): Json<Json_>| {
                    let resp = input_response.clone();
                    async move {
                        s.push("POST", "/gui/input", body);
                        Json((*resp).clone())
                    }
                }),
            )
            .route(
                "/gui/prompt",
                post(move |State(s): State<Recorded>, Json(body): Json<Json_>| {
                    let resp = prompt_response.clone();
                    async move {
                        s.push("POST", "/gui/prompt", body);
                        Json((*resp).clone())
                    }
                }),
            )
            .route(
                "/gui/command",
                // Answers like the shell: an unknown command fails, and a
                // request carrying `confirm` is told the questions answered.
                post(|State(s): State<Recorded>, Json(body): Json<Json_>| async move {
                    s.push("POST", "/gui/command", body.clone());
                    let invocation = body["invocation"].as_str().unwrap_or_default().to_string();
                    if invocation.starts_with("bogus") {
                        return Json(json!({"event": "error",
                                           "message": format!("unknown command: {invocation}")}));
                    }
                    match body.get("confirm") {
                        Some(c) if !c.is_null() => Json(json!({"event": "ok",
                            "confirmations": ["Send the file to the trash?", "Really?"]})),
                        _ => Json(json!({"event": "ok"})),
                    }
                }),
            )
            .route(
                "/__media-probe",
                // A path naming its verdict: `slow` in it is a slow stream,
                // `missing` one lacking a decoder, anything else plays.
                get(|Query(q): Query<std::collections::HashMap<String, String>>| async move {
                    let path = q.get("path").cloned().unwrap_or_default();
                    if path.contains("slow") {
                        Json(json!({"missing": [], "slow": "AV1 3840×2160 at 60 fps is slow"}))
                    } else if path.contains("missing") {
                        Json(json!({"missing": ["AV1 decoder"], "slow": null}))
                    } else {
                        Json(json!({"missing": [], "slow": null}))
                    }
                }),
            )
            .route(
                "/gui/workspaces/{id}/messages",
                get(|Path(id): Path<String>| async move { stub_messages(&id) }),
            )
            .route(
                "/gui/workspaces/{id}/vars/{key}",
                get(|Path((id, key)): Path<(String, String)>| async move { stub_var(&id, &key) }),
            )
            .with_state(state);

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    StubGui { url: format!("http://127.0.0.1:{}", addr.port()), recorded }
}

fn stub() -> StubGui {
    start_stub(
        json!({"event": "answer", "value": "1"}),
        json!({"event": "confirm", "text": "jazz"}),
    )
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

fn mf_gui(gui: &StubGui, args: &[&str]) -> Out {
    mf_gui_run(gui, args, None)
}

/// `mf gui …` as the GUI itself launches a script: with the run id it injects.
fn mf_gui_as_script(gui: &StubGui, args: &[&str], task: &str) -> Out {
    mf_gui_run(gui, args, Some(task))
}

fn mf_gui_run(gui: &StubGui, args: &[&str], task: Option<&str>) -> Out {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mf"));
    cmd.args(["--config", concat!(env!("CARGO_MANIFEST_DIR"), "/default-config/config.toml")]);
    cmd.arg("gui").arg("--gui-url").arg(&gui.url).args(args);
    cmd.env_remove("METAFOLDER_GUI_URL");
    match task {
        Some(task) => cmd.env("METAFOLDER_GUI_TASK", task),
        None => cmd.env_remove("METAFOLDER_GUI_TASK"),
    };
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::null());
    let output = cmd.output().unwrap();
    Out {
        code: output.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn assert_ok(out: &Out) {
    assert_eq!(out.code, 0, "expected success.\nstdout: {}\nstderr: {}", out.stdout, out.stderr);
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[test]
fn test_gui_status_prints_json() {
    let gui = stub();
    let out = mf_gui(&gui, &["status"]);
    assert_ok(&out);
    let parsed: Json_ = serde_json::from_str(&out.stdout).expect("status should print JSON");
    assert_eq!(parsed["daemon_connected"], true);
}

#[test]
fn test_gui_repo_prints_the_focused_workspace_repo() {
    let gui = stub();
    let out = mf_gui(&gui, &["repo"]);
    assert_ok(&out);
    assert_eq!(out.stdout.trim(), "11111111111111111111111111111111");
}

#[test]
fn test_gui_url_from_environment() {
    let gui = stub();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mf"));
    cmd.args(["--config", concat!(env!("CARGO_MANIFEST_DIR"), "/default-config/config.toml")]);
    cmd.args(["gui", "repo"]).env("METAFOLDER_GUI_URL", &gui.url);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::null());
    let output = cmd.output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "11111111111111111111111111111111");
}

#[test]
fn test_gui_workspace_new_and_rm() {
    let gui = stub();
    let out = mf_gui(&gui, &["workspace", "new", "--repo", "22222222222222222222222222222222"]);
    assert_ok(&out);
    assert_eq!(out.stdout.trim(), "ws-9");

    let out = mf_gui(&gui, &["workspace", "rm", "ws-9"]);
    assert_ok(&out);

    let requests = gui.recorded.all();
    assert_eq!(
        requests[0],
        (
            "POST".into(),
            "/gui/workspaces".into(),
            json!({"active_repo": "22222222222222222222222222222222"})
        )
    );
    assert_eq!(requests[1].1, "/gui/workspaces/ws-9");
}

/// `--left`/`--right` name the panel each slot shows the first time the
/// workspace is put there, so a script's scratch workspace never mounts the
/// default panel. Absent, the request is exactly what it always was.
#[test]
fn test_gui_workspace_new_names_its_panels() {
    let gui = stub();
    let out = mf_gui(&gui, &["workspace", "new", "--left", "file", "--right", "metarecord-detail"]);
    assert_ok(&out);
    assert_eq!(
        gui.recorded.all()[0].2,
        json!({"panels": {"left": "file", "right": "metarecord-detail"}})
    );

    let gui = stub();
    assert_ok(&mf_gui(&gui, &["workspace", "new", "--left", "file"]));
    assert_eq!(gui.recorded.all()[0].2, json!({"panels": {"left": "file"}}));
}

/// A script's calls carry the run id the GUI injected, so the workspace it
/// creates and the questions it asks belong to it (doc "Script sessions").
#[test]
fn test_a_script_run_carries_its_run_id() {
    let gui = stub();
    assert_ok(&mf_gui_as_script(&gui, &["workspace", "new"], "script-3"));
    assert_ok(&mf_gui_as_script(&gui, &["input", "y", "n"], "script-3"));
    assert_ok(&mf_gui_as_script(&gui, &["prompt", "Tag: "], "script-3"));

    let requests = gui.recorded.all();
    assert_eq!(requests[0].2["task"], json!("script-3"));
    assert_eq!(requests[1].2["task"], json!("script-3"));
    assert_eq!(requests[2].2["task"], json!("script-3"));
    // Outside the GUI the field is absent, not null: the request is exactly
    // what it always was.
    let gui = stub();
    assert_ok(&mf_gui(&gui, &["workspace", "new"]));
    assert!(gui.recorded.all()[0].2.get("task").is_none());
}

#[test]
fn test_gui_layout_get_one_slot_and_set() {
    let gui = stub();
    let out = mf_gui(&gui, &["layout"]);
    assert_ok(&out);
    assert_eq!(out.stdout, "left ws-1\nright -\n");

    let out = mf_gui(&gui, &["layout", "left"]);
    assert_ok(&out);
    assert_eq!(out.stdout.trim(), "ws-1");

    let out = mf_gui(&gui, &["layout", "right"]);
    assert_ok(&out);
    assert_eq!(out.stdout.trim(), "-");

    let out = mf_gui(&gui, &["layout", "left", "ws-2"]);
    assert_ok(&out);
    let out = mf_gui(&gui, &["layout", "right", "-"]);
    assert_ok(&out);

    let requests = gui.recorded.all();
    assert_eq!(requests[0], ("PUT".into(), "/gui/layout".into(), json!({"left": "ws-2"})));
    assert_eq!(requests[1], ("PUT".into(), "/gui/layout".into(), json!({"right": null})));
}

#[test]
fn test_gui_view_set_and_get() {
    let gui = stub();
    let out = mf_gui(&gui, &["view", "left", "file", "--path", "/tmp/img.jpg"]);
    assert_ok(&out);
    let out = mf_gui(&gui, &["view", "right", "entry-detail"]);
    assert_ok(&out);

    let requests = command_bodies(&gui);
    assert_eq!(requests[0]["invocation"], json!(["slot:show", "left", "file", "/tmp/img.jpg"]));
    assert_eq!(requests[1]["invocation"], json!(["slot:show", "right", "entry-detail"]));

    let out = mf_gui(&gui, &["view", "left"]);
    assert_ok(&out);
    assert_eq!(out.stdout.trim(), "entry-list");
}

/// `--state` promised an "initial panel state" the GUI never read: the route
/// keeps `type` and `path` and drops the rest, so the option did nothing and
/// said nothing. It is gone, and asking for it is a usage error with no request
/// sent — not a silent success.
#[test]
fn test_gui_view_has_no_state_option() {
    let gui = stub();
    let out = mf_gui(&gui, &["view", "left", "file", "--state", "{}"]);
    assert_eq!(out.code, 2, "stdout: {}\nstderr: {}", out.stdout, out.stderr);
    assert!(gui.recorded.all().is_empty());
}

/// An empty `--path` is a value, not an absent option: it travels as `""` and
/// tells the GUI to CLEAR the selection (doc "slot:show").
/// A shipped script that previews the entry it is asking about needs to say
/// "no file" — dropping the option would mean "leave it alone", which leaves
/// the previous question's file on screen.
#[test]
fn test_gui_view_forwards_an_empty_path() {
    let gui = stub();
    assert_ok(&mf_gui(&gui, &["view", "left", "file", "--path", ""]));
    assert_eq!(command_bodies(&gui)[0]["invocation"], json!(["slot:show", "left", "file", ""]));
}

/// A path is one argument, whatever it holds: the array is not parsed as text.
#[test]
fn test_gui_view_keeps_a_path_with_spaces_whole() {
    let gui = stub();
    assert_ok(&mf_gui(&gui, &["view", "left", "viewer", "--path", "/a b/c d.jpg"]));
    assert_eq!(
        command_bodies(&gui)[0]["invocation"],
        json!(["slot:show", "left", "viewer", "/a b/c d.jpg"])
    );
}

#[test]
fn test_gui_message_with_workspace_and_timeout() {
    let gui = stub();
    let out = mf_gui(&gui, &["message", "hello", "--workspace", "ws-1", "--timeout-ms", "500"]);
    assert_ok(&out);
    let requests = gui.recorded.all();
    assert_eq!(
        requests[0],
        (
            "POST".into(),
            "/gui/message?workspace_id=ws-1".into(),
            json!({"text": "hello", "timeout_ms": 500})
        )
    );
}

#[test]
fn test_gui_input_prints_the_answer() {
    let gui = stub();
    let out = mf_gui(&gui, &["input", "1", "2", "escape"]);
    assert_ok(&out);
    assert_eq!(out.stdout.trim(), "1");
    let requests = gui.recorded.all();
    assert_eq!(
        requests[0],
        (
            "POST".into(),
            "/gui/input".into(),
            json!({"keys": ["1", "2", "escape"], "prompt": null, "timeout_ms": null})
        )
    );
}

// `--prompt` carries the question shown in the GUI's dedicated input bar.
#[test]
fn test_gui_input_sends_the_prompt_question() {
    let gui = stub();
    let out = mf_gui(&gui, &["input", "y", "n", "--prompt", "Keep it? "]);
    assert_ok(&out);
    let requests = gui.recorded.all();
    assert_eq!(
        requests[0],
        (
            "POST".into(),
            "/gui/input".into(),
            json!({"keys": ["y", "n"], "prompt": "Keep it? ", "timeout_ms": null})
        )
    );
}

#[test]
fn test_gui_input_timeout_fails() {
    let gui = start_stub(json!({"event": "timeout"}), json!({"event": "confirm", "text": ""}));
    let out = mf_gui(&gui, &["input", "1", "--timeout-ms", "10"]);
    assert_eq!(out.code, 1, "stdout: {}", out.stdout);
    assert_eq!(out.stdout, "");
}

#[test]
fn test_gui_prompt_prints_the_text() {
    let gui = stub();
    let out = mf_gui(&gui, &["prompt", "Tag name: "]);
    assert_ok(&out);
    assert_eq!(out.stdout.trim(), "jazz");
    let requests = gui.recorded.all();
    assert_eq!(
        requests[0],
        (
            "POST".into(),
            "/gui/prompt".into(),
            json!({"prompt": "Tag name: ", "completions": [], "timeout_ms": null})
        )
    );
}

#[test]
fn test_gui_prompt_with_completions() {
    let gui = stub();
    let out = mf_gui(&gui, &["prompt", "Tag: ", "--completion", "jazz", "--completion", "rock"]);
    assert_ok(&out);
    let requests = gui.recorded.all();
    assert_eq!(
        requests[0],
        (
            "POST".into(),
            "/gui/prompt".into(),
            json!({"prompt": "Tag: ", "completions": ["jazz", "rock"], "timeout_ms": null})
        )
    );
}

#[test]
fn test_gui_prompt_with_completions_from_stdin() {
    let gui = stub();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mf"));
    cmd.args(["--config", concat!(env!("CARGO_MANIFEST_DIR"), "/default-config/config.toml")]);
    cmd.args(["gui", "--gui-url", &gui.url, "prompt", "Tag: ", "--completions-stdin"]);
    cmd.env_remove("METAFOLDER_GUI_URL");
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    use std::io::Write as _;
    child.stdin.take().unwrap().write_all(b"jazz\nrock\n\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let requests = gui.recorded.all();
    assert_eq!(
        requests[0],
        (
            "POST".into(),
            "/gui/prompt".into(),
            json!({"prompt": "Tag: ", "completions": ["jazz", "rock"], "timeout_ms": null})
        )
    );
}

#[test]
fn test_gui_prompt_cancel_fails() {
    let gui = start_stub(json!({"event": "answer", "value": ""}), json!({"event": "cancel"}));
    let out = mf_gui(&gui, &["prompt", "Tag name: "]);
    assert_eq!(out.code, 1, "stdout: {}", out.stdout);
    assert_eq!(out.stdout, "");
}

// ── mf gui query / mf gui selected (doc "Scripting the GUI") ───────────────────

const SEL_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SEL_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// The workspace variables the stub GUI holds, one workspace per situation a
/// script can meet: `ws-1` (focused) shows a query, `ws-2` also has a checkbox
/// selection, `ws-3` never ran its list, `ws-4` shows everything. Any other id
/// is an unknown workspace.
fn stub_var(id: &str, key: &str) -> axum::response::Response {
    use axum::response::IntoResponse;
    let value = match (id, key) {
        ("ws-1", "metarecord-list:effective-query-text") => json!("rating > 3"),
        ("ws-2", "selected_metarecords") => json!([SEL_A, SEL_B]),
        ("ws-2", "metarecord-list:effective-query-text") => json!("x = 1"),
        ("ws-4", "selected_metarecords") => json!([]),
        ("ws-4", "metarecord-list:effective-query-text") => json!(""),
        ("ws-1" | "ws-2" | "ws-3" | "ws-4", _) => Json_::Null,
        _ => {
            return (
                axum::http::StatusCode::NOT_FOUND,
                Json(json!({"error": format!("unknown workspace: {id}")})),
            )
                .into_response()
        }
    };
    Json(json!({ "value": value })).into_response()
}

#[test]
fn test_gui_query_prints_what_the_focused_workspace_shows() {
    let gui = stub();
    let out = mf_gui(&gui, &["query"]);
    assert_ok(&out);
    assert_eq!(out.stdout, "rating > 3\n");
}

#[test]
fn test_gui_query_prints_the_query_even_when_records_are_checked() {
    // The selection has its own command (`mf gui selected`); `mf gui query` is
    // what the list shows, whatever is checked — no precedence to second-guess.
    let gui = stub();
    let out = mf_gui(&gui, &["query", "--workspace", "ws-2"]);
    assert_ok(&out);
    assert_eq!(out.stdout, "x = 1\n");
}

#[test]
fn test_gui_query_prints_an_empty_line_for_match_all() {
    // An empty selection falls through, and the list showing everything is the
    // empty query: success with an empty line, which a script reads as "all".
    let gui = stub();
    let out = mf_gui(&gui, &["query", "--workspace", "ws-4"]);
    assert_ok(&out);
    assert_eq!(out.stdout, "\n");
}

#[test]
fn test_gui_query_fails_when_the_list_has_not_run() {
    // Nothing published is NOT "match all": answering "everything" there would
    // turn a script loose on the whole repository.
    let gui = stub();
    let out = mf_gui(&gui, &["query", "--workspace", "ws-3"]);
    assert_eq!(out.code, 1, "stdout: {} stderr: {}", out.stdout, out.stderr);
    assert!(out.stdout.is_empty(), "nothing on stdout: {}", out.stdout);
    assert!(out.stderr.contains("ws-3"), "the error names the workspace: {}", out.stderr);
}

#[test]
fn test_gui_query_on_an_unknown_workspace_fails() {
    let gui = stub();
    let out = mf_gui(&gui, &["query", "--workspace", "ws-404"]);
    assert_eq!(out.code, 1, "stdout: {} stderr: {}", out.stdout, out.stderr);
    assert!(out.stderr.contains("unknown workspace"), "stderr: {}", out.stderr);
}

// ── mf gui selected ───────────────────────────────────────────────────────────

#[test]
fn test_gui_selected_prints_the_checked_uuids_one_per_line() {
    // The selection half of the old combined precedence, as its own command:
    // one UUID per line, so a script can count, filter, or join them into the
    // bare-UUID OR query the bulk commands spell.
    let gui = stub();
    let out = mf_gui(&gui, &["selected", "--workspace", "ws-2"]);
    assert_ok(&out);
    assert_eq!(out.stdout, format!("{SEL_A}\n{SEL_B}\n"));
}

#[test]
fn test_gui_selected_prints_nothing_when_nothing_is_checked() {
    // An empty selection is a real state, not a failure: no lines, exit 0. A
    // workspace whose list never ran publishes no selection variable either —
    // the same answer, since there is nothing to check.
    let gui = stub();
    for ws in ["ws-3", "ws-4"] {
        let out = mf_gui(&gui, &["selected", "--workspace", ws]);
        assert_ok(&out);
        assert_eq!(out.stdout, "", "ws-{ws}: nothing checked");
    }
}

#[test]
fn test_gui_selected_on_an_unknown_workspace_fails() {
    let gui = stub();
    let out = mf_gui(&gui, &["selected", "--workspace", "ws-404"]);
    assert_eq!(out.code, 1, "stdout: {} stderr: {}", out.stdout, out.stderr);
    assert!(out.stderr.contains("unknown workspace"), "stderr: {}", out.stderr);
}

// ── mf gui messages / status-bar ──────────────────────────────────────────────

/// `ws-1` (focused) has a log and a status, `ws-3` neither; any other id is
/// unknown.
fn stub_messages(id: &str) -> axum::response::Response {
    use axum::response::IntoResponse;
    match id {
        "ws-1" => Json(json!({
            "messages": [
                {"ts_ms": 1, "text": "Scanning…"},
                {"ts_ms": 2, "text": "Duplicates: 1 groups."},
                {"ts_ms": 3, "text": "{\n  \"groups\": 1\n}"},
            ],
            "status": {"ts_ms": 2, "text": "Duplicates: 1 groups.", "kind": "info"},
        }))
        .into_response(),
        "ws-3" => Json(json!({"messages": [], "status": null})).into_response(),
        _ => (
            axum::http::StatusCode::NOT_FOUND,
            Json(json!({"error": format!("unknown workspace: {id}")})),
        )
            .into_response(),
    }
}

#[test]
fn test_gui_messages_prints_the_focused_workspace_log() {
    let gui = stub();
    let out = mf_gui(&gui, &["messages"]);
    assert_ok(&out);
    assert_eq!(out.stdout, "Scanning…\nDuplicates: 1 groups.\n{\n  \"groups\": 1\n}\n");
}

#[test]
fn test_gui_messages_last_keeps_the_newest_entries() {
    let gui = stub();
    let out = mf_gui(&gui, &["messages", "--last", "2"]);
    assert_ok(&out);
    assert_eq!(out.stdout, "Duplicates: 1 groups.\n{\n  \"groups\": 1\n}\n");
}

#[test]
fn test_gui_messages_on_an_empty_or_unknown_workspace() {
    let gui = stub();
    let out = mf_gui(&gui, &["messages", "--workspace", "ws-3"]);
    assert_ok(&out);
    assert_eq!(out.stdout, "");

    let out = mf_gui(&gui, &["messages", "--workspace", "ws-404"]);
    assert_eq!(out.code, 1, "stdout: {} stderr: {}", out.stdout, out.stderr);
    assert!(out.stderr.contains("unknown workspace"), "stderr: {}", out.stderr);
}

#[test]
fn test_gui_status_bar_prints_the_kind_and_the_text() {
    let gui = stub();
    let out = mf_gui(&gui, &["status-bar"]);
    assert_ok(&out);
    assert_eq!(out.stdout, "info\tDuplicates: 1 groups.\n");
}

#[test]
fn test_gui_status_bar_prints_nothing_when_nothing_was_posted() {
    let gui = stub();
    let out = mf_gui(&gui, &["status-bar", "--workspace", "ws-3"]);
    assert_ok(&out);
    assert_eq!(out.stdout, "");
}

// ── mf gui command ────────────────────────────────────────────────────────────

fn command_bodies(gui: &StubGui) -> Vec<Json_> {
    gui.recorded.all().into_iter().filter(|(_, p, _)| p == "/gui/command").map(|r| r.2).collect()
}

#[test]
fn test_gui_command_runs_the_invocation_and_prints_nothing() {
    let gui = stub();
    let out = mf_gui(&gui, &["command", "panel:open", "here", "viewer"]);
    assert_ok(&out);
    assert_eq!(out.stdout, "");
    let bodies = command_bodies(&gui);
    assert_eq!(bodies[0]["invocation"], "panel:open here viewer");
    assert!(bodies[0].get("confirm").is_none(), "no answer unless asked: {}", bodies[0]);
}

#[test]
fn test_gui_command_failure_is_exit_1_with_the_message() {
    let gui = stub();
    let out = mf_gui(&gui, &["command", "bogus:cmd"]);
    assert_eq!(out.code, 1);
    assert!(out.stderr.contains("unknown command: bogus:cmd"), "stderr: {}", out.stderr);
}

#[test]
fn test_gui_command_confirm_answers_and_prints_the_questions() {
    let gui = stub();
    let out = mf_gui(&gui, &["command", "--confirm", "yes", "metarecord:trash"]);
    assert_ok(&out);
    assert_eq!(out.stdout, "Send the file to the trash?\nReally?\n");

    let out = mf_gui(&gui, &["command", "--confirm", "no", "metarecord:trash"]);
    assert_ok(&out);
    let bodies = command_bodies(&gui);
    assert_eq!(bodies[0]["confirm"], json!(true));
    assert_eq!(bodies[1]["confirm"], json!(false));
}

#[test]
fn test_gui_command_confirm_takes_yes_or_no() {
    let gui = stub();
    let out = mf_gui(&gui, &["command", "--confirm", "maybe", "metarecord:trash"]);
    assert_eq!(out.code, 2, "stderr: {}", out.stderr);
    assert!(command_bodies(&gui).is_empty());
}

#[test]
fn test_gui_media_probe_says_how_a_file_would_play() {
    let gui = stub();
    let out = mf_gui(&gui, &["media-probe", "/films/slow film.webm"]);
    assert_ok(&out);
    assert_eq!(out.stdout, "slow\tAV1 3840×2160 at 60 fps is slow\n");

    let out = mf_gui(&gui, &["media-probe", "/films/missing.webm"]);
    assert_ok(&out);
    assert_eq!(out.stdout, "missing\tAV1 decoder\n");

    let out = mf_gui(&gui, &["media-probe", "/films/fine.mkv"]);
    assert_ok(&out);
    assert_eq!(out.stdout, "", "a file that plays prints nothing");
}
