use super::*;
use crate::config::Config;
use crate::input::Input;
use crate::services::command_loader::ExternalCommand;
use crossterm::event::KeyModifiers;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use test_util::{models_entry, EnvRestore};

#[path = "../test_util.rs"]
mod test_util;

fn external_commands() -> Vec<ExternalCommand> {
    vec![ExternalCommand {
        name: "review".to_string(),
        description: "Review code".to_string(),
        body: "Review this carefully.".to_string(),
    }]
}

// ── hard-coded app-level shortcuts (readline / emacs) ──────────────────────

#[test]
fn submit_chord_is_enter_and_shift_enter() {
    assert!(is_submit_chord(&KeyEvent::new(
        KeyCode::Enter,
        event::KeyModifiers::empty()
    )));
    // Terminals that can report modifiers deliver Shift+Enter as Enter+SHIFT.
    assert!(is_submit_chord(&KeyEvent::new(
        KeyCode::Enter,
        event::KeyModifiers::SHIFT
    )));
    // Alt+Enter / Ctrl+Enter are newlines, not submits.
    assert!(!is_submit_chord(&KeyEvent::new(
        KeyCode::Enter,
        event::KeyModifiers::ALT
    )));
    assert!(!is_submit_chord(&KeyEvent::new(
        KeyCode::Enter,
        event::KeyModifiers::CONTROL
    )));
}

#[test]
fn insert_newline_chord_covers_ctrl_j_alt_enter_and_ctrl_enter() {
    assert!(is_insert_newline_chord(&KeyEvent::new(
        KeyCode::Char('j'),
        event::KeyModifiers::CONTROL
    )));
    // Uppercase J is the same physical key.
    assert!(is_insert_newline_chord(&KeyEvent::new(
        KeyCode::Char('J'),
        event::KeyModifiers::CONTROL
    )));
    assert!(is_insert_newline_chord(&KeyEvent::new(
        KeyCode::Enter,
        event::KeyModifiers::ALT
    )));
    assert!(is_insert_newline_chord(&KeyEvent::new(
        KeyCode::Enter,
        event::KeyModifiers::CONTROL
    )));
    // Plain Enter submits; plain J / Alt+J are not newlines.
    assert!(!is_insert_newline_chord(&KeyEvent::new(
        KeyCode::Enter,
        event::KeyModifiers::empty()
    )));
    assert!(!is_insert_newline_chord(&KeyEvent::new(
        KeyCode::Char('j'),
        event::KeyModifiers::empty()
    )));
    assert!(!is_insert_newline_chord(&KeyEvent::new(
        KeyCode::Char('j'),
        event::KeyModifiers::ALT
    )));
}

#[test]
fn ctrl_shift_j_is_not_a_newline_chord() {
    // Modifier bits are compared exactly, so Ctrl+Shift+J is never hijacked.
    assert!(!is_insert_newline_chord(&KeyEvent::new(
        KeyCode::Char('j'),
        event::KeyModifiers::CONTROL | event::KeyModifiers::SHIFT
    )));
}

#[test]
fn history_chords_are_ctrl_p_and_ctrl_n() {
    assert!(is_history_previous_chord(&KeyEvent::new(
        KeyCode::Char('p'),
        event::KeyModifiers::CONTROL
    )));
    assert!(is_history_next_chord(&KeyEvent::new(
        KeyCode::Char('n'),
        event::KeyModifiers::CONTROL
    )));
    assert!(!is_history_previous_chord(&KeyEvent::new(
        KeyCode::Char('p'),
        event::KeyModifiers::empty()
    )));
    assert!(!is_history_next_chord(&KeyEvent::new(
        KeyCode::Char('n'),
        event::KeyModifiers::ALT
    )));
}

#[test]
fn copy_and_cut_chords() {
    assert!(is_copy_chord(&KeyEvent::new(
        KeyCode::Insert,
        event::KeyModifiers::CONTROL
    )));
    assert!(is_copy_chord(&KeyEvent::new(
        KeyCode::Insert,
        event::KeyModifiers::CONTROL | event::KeyModifiers::SHIFT
    )));
    assert!(!is_copy_chord(&KeyEvent::new(
        KeyCode::Insert,
        event::KeyModifiers::empty()
    )));
    assert!(is_cut_chord(&KeyEvent::new(
        KeyCode::Char('x'),
        event::KeyModifiers::CONTROL
    )));
    assert!(!is_cut_chord(&KeyEvent::new(
        KeyCode::Char('x'),
        event::KeyModifiers::empty()
    )));
}

#[test]
fn leave_subagent_view_key_is_plain_left_only() {
    // Plain Left leaves the subagent view; a modified Left and the former
    // Shift+Up shortcut must not (modifier bits are compared exactly).
    for (code, modifiers, expected) in [
        (KeyCode::Left, event::KeyModifiers::empty(), true),
        (KeyCode::Left, event::KeyModifiers::SHIFT, false),
        (KeyCode::Up, event::KeyModifiers::SHIFT, false),
    ] {
        assert_eq!(
            is_leave_subagent_view_key(&KeyEvent::new(code, modifiers)),
            expected,
            "{code:?} with {modifiers:?}"
        );
    }
}

#[test]
fn only_alt_left_and_right_pan_the_wide_table() {
    // Bare Left/Right must stay on the caret and on "leave subagent view":
    // they are the primary editing keys and must not depend on whether a
    // wide table happens to be on screen.
    for (code, modifiers, expected) in [
        (KeyCode::Left, event::KeyModifiers::ALT, Some(-1)),
        (KeyCode::Right, event::KeyModifiers::ALT, Some(1)),
        // Unrelated keys, even with Alt, never pan.
        (KeyCode::Up, event::KeyModifiers::ALT, None),
        (KeyCode::Char('h'), event::KeyModifiers::ALT, None),
    ] {
        assert_eq!(
            wide_table_pan_direction(&KeyEvent::new(code, modifiers)),
            expected,
            "{code:?} with {modifiers:?}"
        );
    }
    // No other modifier combination on Left/Right pans either.
    for modifiers in [
        event::KeyModifiers::empty(),
        event::KeyModifiers::SHIFT,
        event::KeyModifiers::CONTROL,
        event::KeyModifiers::ALT | event::KeyModifiers::SHIFT,
    ] {
        for code in [KeyCode::Left, KeyCode::Right] {
            assert_eq!(
                wide_table_pan_direction(&KeyEvent::new(code, modifiers)),
                None,
                "{code:?} with {modifiers:?} must not pan"
            );
        }
    }
}

#[test]
fn external_command_expands_exact_first_token_and_appends_user_input() {
    // The first token must match the command name exactly ("/review-extra"
    // and "/reviewer" do not expand); user input after the token is
    // appended to the body after a blank line.
    for (input, expected) in [
        ("/review", Some(("Review this carefully.", ""))),
        (
            "/review src/main.rs 看一下边界条件",
            Some((
                "Review this carefully.\n\nsrc/main.rs 看一下边界条件",
                "src/main.rs 看一下边界条件",
            )),
        ),
        ("/review-extra input", None),
        ("/reviewer input", None),
    ] {
        assert_eq!(
            expand_external_command(input, &external_commands()),
            expected.map(|(body, arguments)| {
                (
                    body.to_string(),
                    xiaoo_api::chat::CommandContext {
                        command: "review".to_string(),
                        arguments: arguments.to_string(),
                    },
                )
            }),
            "input {input:?}"
        );
    }
}

#[test]
fn external_command_with_empty_body_uses_user_input() {
    let commands = vec![ExternalCommand {
        name: "ask".to_string(),
        description: String::new(),
        body: String::new(),
    }];
    assert_eq!(
        expand_external_command("/ask hello", &commands),
        Some((
            "hello".to_string(),
            xiaoo_api::chat::CommandContext {
                command: "ask".to_string(),
                arguments: "hello".to_string()
            }
        ))
    );
}

// ── app-level integration through the real dispatch ────────────────────────
// Lock in the hard-coded Ctrl+X cut, Ctrl+Insert copy, Ctrl+P/N history,
// Ctrl+J / Alt+Enter / Ctrl+Enter newline and Enter / Shift+Enter submit
// *through the real dispatch* — `App::handle_key_event`, which resolves
// copy/cut at the top and the remaining app-level chords inside
// `handle_editing_mode_key` — not merely the Input helpers, so the tests are
// deterministic on any developer machine. The clipboard may be absent in CI,
// so copy/cut feedback is asserted as "attempted" (either the success or the
// error notice) and the deterministic line-state is what is checked precisely.

fn test_app() -> App {
    let config = Config::default();
    App::new_with_config(
        &config,
        PathBuf::from("/nonexistent/endside-test-config.toml"),
        PathBuf::from("/tmp/endside-test-workspace"),
        None,
    )
    .expect("App::new_with_config must build a headless test app")
}

fn select_text(input: &mut Input, start: usize, end: usize) {
    input.set_cursor(start);
    input.set_anchor();
    input.set_cursor(end);
}

fn copy_feedback(app: &App) -> bool {
    app.state.copy_notice.is_some() || app.state.copy_error_notice.is_some()
}

/// Force `copy_to_clipboard` onto its deterministic OSC-52 fallback (writes an
/// escape sequence to this test's captured stdout and returns `Ok`) instead of
/// shelling out to `wl-copy` / `xclip` / `xsel` / arboard bound to the host's
/// live display.
///
/// The dev machines these tests run on often have `DISPLAY` / `WAYLAND_DISPLAY`
/// set (e.g. a VNC/Xvfb) with no *working* clipboard daemon behind them; the
/// real `copy_to_clipboard` then blocks synchronously in `wl-copy` / `arboard`
/// for minutes (it also hangs the TUI event loop!). The vars are removed
/// process-wide and deliberately NOT restored: the test binary exits right
/// after, and concurrent removal from several tests is idempotent.
fn force_deterministic_clipboard_path() {
    // Edition 2021: std::env mutation is not yet `unsafe`.
    std::env::remove_var("WAYLAND_DISPLAY");
    std::env::remove_var("DISPLAY");
    std::env::remove_var("TMUX");
}

#[tokio::test]
async fn ctrl_x_cuts_selected_text_through_real_dispatch() {
    force_deterministic_clipboard_path();
    let mut app = test_app();
    let mut input = Input::from("hello world");
    select_text(&mut input, 6, 11); // "world"
    app.state.chat_state.input = input;

    app.handle_key_event(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL))
        .await
        .expect("dispatch Ctrl+X");

    // The cut ran — selection removed, caret back at the range start
    // (independent of whether the headless clipboard actually worked)…
    assert_eq!(app.state.chat_state.input.value(), "hello ");
    assert_eq!(app.state.chat_state.input.cursor(), 6);
    assert!(app.state.chat_state.input.selected_text().is_none());
    // …the clipboard was attempted, and Ctrl+X never quit the app:
    assert!(copy_feedback(&app), "cut must report clipboard feedback");
    assert!(!app.state.should_quit);
}

#[tokio::test]
async fn ctrl_x_without_selection_is_a_noop_through_dispatch() {
    let mut app = test_app();
    let mut input = Input::from("hello");
    input.set_cursor(3);
    app.state.chat_state.input = input;

    app.handle_key_event(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL))
        .await
        .expect("dispatch Ctrl+X");

    assert_eq!(app.state.chat_state.input.value(), "hello");
    assert_eq!(app.state.chat_state.input.cursor(), 3);
    assert!(!copy_feedback(&app), "no selection ⇒ no cut/copy attempt");
    assert!(!app.state.should_quit);
}

// ── Ctrl+C quit confirmation ────────────────────────────────────────────────
// Ctrl+C must ask before quitting so a stray SIGINT cannot throw away an
// in-flight turn or a half-written prompt. Assertions use only observable
// behaviour (`should_quit` / input state), so the same tests compile against
// the pre-change tree and fail there.

#[tokio::test]
async fn ctrl_c_does_not_quit_before_confirmation() {
    let mut app = test_app();

    app.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
        .await
        .expect("dispatch Ctrl+C");
    assert!(
        !app.state.should_quit,
        "Ctrl+C must ask for confirmation instead of quitting"
    );

    // Esc dismisses the confirmation and keeps the TUI alive.
    app.handle_key_event(KeyEvent::new(KeyCode::Esc, event::KeyModifiers::empty()))
        .await
        .expect("dispatch Esc");
    assert!(!app.state.should_quit);
    assert!(!app.state.quit_via_interrupt);

    // Esc opens a 5ms window where stray sequence remnants are dropped (see
    // `esc_discard_until`); real key presses are >50ms apart, tests are not.
    tokio::time::sleep(Duration::from_millis(10)).await;

    // Once the prompt is closed, typing reaches the input again.
    app.handle_key_event(KeyEvent::new(
        KeyCode::Char('k'),
        event::KeyModifiers::empty(),
    ))
    .await
    .expect("type after cancel");
    assert_eq!(app.state.chat_state.input.value(), "k");
}

#[tokio::test]
async fn enter_confirms_the_pending_quit() {
    let mut app = test_app();
    app.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
        .await
        .expect("dispatch Ctrl+C");
    assert!(!app.state.should_quit);

    app.handle_key_event(KeyEvent::new(KeyCode::Enter, event::KeyModifiers::empty()))
        .await
        .expect("confirm quit");

    assert!(app.state.should_quit);
    assert!(
        app.state.quit_via_interrupt,
        "a confirmed Ctrl+C exit keeps the interrupt auto-save path"
    );
}

#[tokio::test]
async fn second_ctrl_c_confirms_the_pending_quit() {
    let mut app = test_app();
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);

    app.handle_key_event(ctrl_c).await.expect("first Ctrl+C");
    assert!(!app.state.should_quit);
    app.handle_key_event(ctrl_c).await.expect("second Ctrl+C");

    assert!(app.state.should_quit);
    assert!(app.state.quit_via_interrupt);
}

#[tokio::test]
async fn raw_interrupt_byte_also_asks_before_quitting() {
    let mut app = test_app();
    app.handle_key_event(KeyEvent::new(
        KeyCode::Char('\x03'),
        event::KeyModifiers::empty(),
    ))
    .await
    .expect("dispatch raw 0x03");
    assert!(!app.state.should_quit);

    app.handle_key_event(KeyEvent::new(KeyCode::Enter, event::KeyModifiers::empty()))
        .await
        .expect("confirm quit");
    assert!(app.state.should_quit);
}

/// Ctrl+Insert and Ctrl+Shift+Insert both copy the selection through the
/// real dispatch (`is_copy_chord` accepts either modifier set).
#[tokio::test]
async fn ctrl_insert_variants_copy_selection_through_real_dispatch() {
    force_deterministic_clipboard_path();
    for event in [
        KeyEvent::new(KeyCode::Insert, KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Insert, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
    ] {
        let mut app = test_app();
        let mut input = Input::from("hello world");
        select_text(&mut input, 6, 11); // "world"
        app.state.chat_state.input = input;

        app.handle_key_event(event)
            .await
            .expect("dispatch copy chord");

        // Copy never mutates the line…
        assert_eq!(app.state.chat_state.input.value(), "hello world");
        // …the copy path actually ran (not swallowed by another action):
        assert!(
            copy_feedback(&app),
            "copy chord {event:?} must route to the copy path"
        );
        assert!(!app.state.should_quit);
    }
}

/// Ctrl+J / Alt+Enter / Ctrl+Enter all insert a newline at the caret
/// through the real dispatch instead of submitting.
#[tokio::test]
async fn newline_chords_insert_newline_through_real_dispatch() {
    for event in [
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
        KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
    ] {
        let mut app = test_app();
        let mut input = Input::from("hello world");
        input.set_cursor(6);
        app.state.chat_state.input = input;

        app.handle_key_event(event)
            .await
            .expect("dispatch newline chord");

        assert_eq!(app.state.chat_state.input.value(), "hello \nworld");
        assert_eq!(app.state.chat_state.input.cursor(), 7);
        // A newline is not a submit: still editing, nothing sent.
        assert!(app.state.input_mode == InputMode::Editing);
    }
}

#[tokio::test]
async fn ctrl_shift_j_does_not_insert_newline_through_real_dispatch() {
    // `is_insert_newline_chord` compares the modifier bits *exactly*, so
    // Ctrl+Shift+J must never be hijacked as a newline (and, being a
    // Ctrl+letter chord, must not type either).
    let mut app = test_app();
    let mut input = Input::from("hi");
    input.set_cursor(2);
    app.state.chat_state.input = input;

    app.handle_key_event(KeyEvent::new(
        KeyCode::Char('J'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    ))
    .await
    .expect("dispatch Ctrl+Shift+J");

    assert_eq!(app.state.chat_state.input.value(), "hi");
    assert_eq!(app.state.chat_state.input.cursor(), 2);
    assert!(app.state.input_mode == InputMode::Editing);
}

#[tokio::test]
async fn shift_enter_submits_through_real_dispatch() {
    // Terminals that CAN report modifiers (kitty keyboard / CSI u, delivered
    // even without the app opting in) send Shift+Enter as a distinct
    // `Enter`+SHIFT event. `is_submit_chord` accepts both `Enter`+NONE and
    // `Enter`+SHIFT, so Shift+Enter must go through the real dispatch and
    // actually submit instead of silently no-op'ing.
    //
    // `submit_editing_input` records the line into input history
    // (~/.xiaoo/input_history.json) before anything else, so isolate HOME into
    // a fresh temp dir: the baseline starts empty and the test never reads or
    // writes the developer's real history (same spirit as
    // `force_deterministic_clipboard_path` below).
    let temp_home = std::env::temp_dir().join("xiaoo-endside-shift-enter-test-home");
    let _ = std::fs::remove_dir_all(&temp_home);
    std::fs::create_dir_all(&temp_home).expect("create temp HOME for input-history isolation");
    let _temp_home_guard = EnvRestore::set("HOME", &temp_home);

    let mut app = test_app();
    let mut input = Input::from("hello");
    input.set_cursor(5);
    app.state.chat_state.input = input;

    app.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT))
        .await
        .expect("dispatch Shift+Enter");

    // Recording the submitted line into input history is the reliable
    // "submit actually ran" signal — a no-op regression would have left the
    // history empty.
    assert_eq!(
        app.state.chat_state.input_history,
        vec!["hello".to_string()],
        "Shift+Enter must submit (not silently no-op)"
    );
    assert!(!app.state.should_quit);
}

#[tokio::test]
async fn ctrl_p_recalls_previous_history_through_real_dispatch() {
    let mut app = test_app();
    app.state.chat_state.input_history = vec!["older".to_string(), "newest".to_string()];
    app.state.chat_state.input = Input::from("draft");

    app.handle_key_event(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL))
        .await
        .expect("dispatch Ctrl+P");

    assert_eq!(app.state.chat_state.input.value(), "newest");
}

#[tokio::test]
async fn unbound_alt_letter_does_not_type_through_real_dispatch() {
    // The unbound Alt+letter drop lives in a single place — `handle_input_key`
    // (the main-flow edit arm must not duplicate it and early-return). Alt+Q
    // (never bound) must not type the bare letter; a bound Alt chord on the
    // same path still applies.
    let mut app = test_app();
    let mut input = Input::from("hi");
    input.set_cursor(2);
    app.state.chat_state.input = input;

    app.handle_key_event(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::ALT))
        .await
        .expect("dispatch Alt+Q");

    assert_eq!(
        app.state.chat_state.input.value(),
        "hi",
        "unbound Alt+letter must not type the bare letter"
    );
    assert_eq!(app.state.chat_state.input.cursor(), 2);
    assert!(!app.state.should_quit);

    // Bound Alt chord on the same path is still applied one layer down
    // (Alt+F = word-right): caret moves past the only word.
    input = Input::from("hi");
    input.set_cursor(0);
    app.state.chat_state.input = input;
    app.handle_key_event(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::ALT))
        .await
        .expect("dispatch Alt+F");
    assert_eq!(app.state.chat_state.input.value(), "hi");
    assert_eq!(
        app.state.chat_state.input.cursor(),
        2,
        "bound Alt+F must still move by word through handle_input_key"
    );
}

// ── Official model-list fetch triggering and landing ─────────────────────────
//
// These cases use real key dispatch and the real HTTP client: mockito
// serves a local fake `/models` endpoint and `llm.api_base` points at it.
// Fetch tasks are driven deterministically via `recv().await`, no sleep
// polling; cases that only assert synchronously-written state do not wait
// on the network at all.

fn model(id: &str) -> crate::chat::ModelInfo {
    crate::chat::ModelInfo {
        id: id.to_string(),
        name: id.to_string(),
    }
}

fn model_ids(models: &[crate::chat::ModelInfo]) -> Vec<String> {
    models.iter().map(|model| model.id.clone()).collect()
}

fn model_list_state(app: &App, provider: &str) -> crate::chat::ModelListState {
    app.state.chat_state.model_list_state(provider)
}

/// Point `llm` at the local fake endpoint: only when the provider equals
/// `llm.provider` does `persisted_selection_settings` use the config's
/// api_base (otherwise it falls back to the default table and the request
/// would hit a real vendor). The model id deliberately differs from the
/// official list so assertions can prove the official result really
/// replaced the builtin table.
fn test_app_with_llm(provider: &str, model: &str, api_base: &str) -> App {
    let mut config = Config::default();
    config.llm.provider = provider.to_string();
    config.llm.model = model.to_string();
    config.llm.api_base = api_base.to_string();
    App::new_with_config(
        &config,
        PathBuf::from("/nonexistent/endside-test-config.toml"),
        PathBuf::from("/tmp/endside-test-workspace"),
        None,
    )
    .expect("App::new_with_config must build a headless test app")
}

fn ready_outcome(
    provider: &str,
    ids: &[&str],
) -> crate::provider_service::ProviderModelFetchOutcome {
    crate::provider_service::ProviderModelFetchOutcome {
        provider: provider.to_string(),
        result: Ok(ids.iter().map(|id| model(id)).collect()),
    }
}

fn failed_outcome(
    provider: &str,
    message: &str,
) -> crate::provider_service::ProviderModelFetchOutcome {
    crate::provider_service::ProviderModelFetchOutcome {
        provider: provider.to_string(),
        result: Err(crate::provider_service::ModelFetchError::Failed(
            message.to_string(),
        )),
    }
}

/// Opening the dialog via `/connect` must start a fetch for the
/// highlighted provider (never fetched → `Builtin` → fetch), and the state
/// is set synchronously so the UI can show "refreshing…" immediately.
#[tokio::test]
async fn opening_connect_schedules_fetch_for_active_provider() {
    let mut server = mockito::Server::new_async().await;
    let _mock = server
        .mock("GET", "/v1/models")
        .with_status(200)
        .with_body(r#"{"data":[{"id":"m1"}]}"#)
        .create_async()
        .await;
    let mut app = test_app_with_llm(
        "openai-compatible",
        "pin-me",
        &format!("{}/v1", server.url()),
    );

    app.open_provider_selection_dialog();

    assert_eq!(
        app.state
            .provider_dialog
            .as_ref()
            .and_then(|dialog| dialog.selected_provider_name()),
        Some("openai-compatible"),
        "配置里的 provider 会被 merge_config_provider 追加进弹窗并预选"
    );
    assert!(
        model_list_state(&app, "openai-compatible").is_loading(),
        "打开弹窗应立即进入 Loading"
    );
}

/// End to end: real HTTP response → report-back → landing. Asserts the
/// official list replaces both copies (dialog + `ChatState`, including the
/// active model pinned to the front) and the state flips to `Ready`;
/// selection preservation by id is covered by `provider_dialog_test` and is
/// not asserted here.
///
/// The provider is `local`: its profile does not require an API key
/// (`api_key_required=false`), so the request really reaches the fake
/// endpoint without fiddling with environment variables.
#[tokio::test]
async fn fetched_official_list_replaces_dialog_models_end_to_end() {
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/v1/models")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"data":[{"id":"official-a"},{"id":"official-b"}]}"#)
        .create_async()
        .await;
    let mut app = test_app_with_llm("local", "pin-me", &format!("{}/v1", server.url()));

    app.open_provider_selection_dialog();
    let (session, outcome) = app
        .model_fetch_rx
        .recv()
        .await
        .expect("拉取任务必定回传结果（join_fetch_outcome 保证 panic 也折成结果）");
    app.apply_model_fetch_outcome(session, outcome);

    mock.assert_async().await;
    let dialog = app.state.provider_dialog.as_ref().expect("弹窗仍然打开");
    let dialog_ids = model_ids(dialog.current_models_ref());
    let chat_ids = model_ids(
        &app.state
            .chat_state
            .available_providers
            .iter()
            .find(|entry| entry.name == "local")
            .expect("provider 仍在目录中")
            .models,
    );

    assert_eq!(
        dialog_ids,
        vec!["pin-me", "official-a", "official-b"],
        "官方列表替换内置列表，配置模型补首位"
    );
    assert_eq!(
        chat_ids, dialog_ids,
        "弹窗副本与 ChatState 必须落到同一份结果上"
    );
    assert!(matches!(
        model_list_state(&app, "local"),
        crate::chat::ModelListState::Ready { .. }
    ));
}

/// Failure landing: list and selection untouched, only an error state is
/// recorded (the flip side of "one success permanently replaces" — failures
/// never roll back and never clear).
#[tokio::test]
async fn failed_fetch_keeps_models_and_records_error() {
    let mut app = test_app_with_llm("openai-compatible", "pin-me", "http://127.0.0.1:1/v1");
    app.open_provider_selection_dialog();
    let dialog = app.state.provider_dialog.as_ref().expect("弹窗打开");
    let before = model_ids(dialog.current_models_ref());
    let selected_before = dialog.selected_model;

    let session = app.state.model_fetch_session;
    app.apply_model_fetch_outcome(session, failed_outcome("openai-compatible", "连接失败"));

    let dialog = app.state.provider_dialog.as_ref().expect("弹窗仍然打开");
    assert_eq!(
        model_ids(dialog.current_models_ref()),
        before,
        "失败不得改动列表"
    );
    assert_eq!(dialog.selected_model, selected_before);
    match model_list_state(&app, "openai-compatible") {
        crate::chat::ModelListState::Failed {
            message,
            hint_only: false,
            ..
        } => assert_eq!(message, "连接失败"),
        other => panic!("失败应记录为 Failed{{hint_only:false}}，实际 {other:?}"),
    }
}

/// When the catalog no longer holds the provider, the catalog write fails
/// (defensive branch: `/new`, snapshot restore and remote rebuild all bump
/// the generation, and those outcomes are dropped at the generation check;
/// this test constructs the state directly by clearing the catalog): it
/// must fall back to `Builtin`, otherwise the next dialog open would
/// present the builtin list as the "official model list" and refuse to
/// re-fetch within the TTL.
#[tokio::test]
async fn outcome_for_provider_missing_from_catalog_falls_back_to_builtin() {
    let mut app = test_app_with_llm("local", "pin-me", "http://127.0.0.1:1/v1");
    app.open_provider_selection_dialog();

    app.state.chat_state.available_providers.clear();
    let session = app.state.model_fetch_session;
    app.apply_model_fetch_outcome(session, ready_outcome("local", &["official-a"]));

    assert!(
        matches!(
            model_list_state(&app, "local"),
            crate::chat::ModelListState::Builtin
        ),
        "目录里没有该 provider 时不得记成 Ready"
    );
}

/// Within one session, `Ctrl+R` is the only path that bypasses the backoff:
/// right after filling in the API key the user should not wait 30s (a
/// session rebuild resetting the state to `Builtin` is a separate path).
#[tokio::test]
async fn ctrl_r_force_refreshes_past_failure_backoff() {
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/v1/models")
        .expect(2)
        .with_status(200)
        .with_body(r#"{"data":[{"id":"m1"}]}"#)
        .create_async()
        .await;
    // The provider is `local`: only when it matches `llm.provider` does the
    // config's api_base apply, otherwise the request would hit a real
    // vendor. The oracle here is the real HTTP mock, not just an
    // is_loading() flip.
    let mut app = test_app_with_llm("local", "pin-me", &format!("{}/v1", server.url()));
    app.open_provider_selection_dialog();
    // Let the dialog-open fetch land first and release its in-flight slot
    // (a same-provider fetch in flight means no duplicate request).
    let (session, outcome) = app.model_fetch_rx.recv().await.expect("首次拉取应回传");
    app.apply_model_fetch_outcome(session, outcome);
    // Simulate "just failed, still inside the 30s backoff window".
    app.state.chat_state.set_model_list_state(
        "local",
        crate::chat::ModelListState::Failed {
            message: "set XIAOO_TEST_UNSET_KEY".to_string(),
            failed_at: Instant::now(),
            hint_only: true,
        },
    );

    app.handle_key_event(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL))
        .await
        .expect("dispatch Ctrl+R");

    assert!(
        model_list_state(&app, "local").is_loading(),
        "Ctrl+R 必须无视退避直接重拉"
    );

    // Wait until this retry actually goes out before checking the request
    // count — otherwise the assertion races ahead of the HTTP call.
    let (session, outcome) = app.model_fetch_rx.recv().await.expect("重试应回传");
    app.apply_model_fetch_outcome(session, outcome);
    mock.assert_async().await;
}

/// Fetch only on provider change: arrow keys inside the Providers column
/// trigger only when the provider actually changes; inside the Models column
/// they just select a model and fire no request.
#[tokio::test]
async fn provider_switch_refetches_only_when_provider_changes() {
    let mut server = mockito::Server::new_async().await;
    let _mock = server
        .mock("GET", "/v1/models")
        .with_status(200)
        .with_body(r#"{"data":[{"id":"m1"}]}"#)
        .create_async()
        .await;
    // The entry after openrouter is minimax: its profile declares no
    // catalog, so the fetch returns Unsupported before any request — this
    // case cannot touch a real vendor endpoint.
    let mut app = test_app_with_llm("openrouter", "or-pin", &format!("{}/v1", server.url()));
    app.open_provider_selection_dialog();
    let session = app.state.model_fetch_session;
    app.apply_model_fetch_outcome(session, ready_outcome("openrouter", &["or-a"]));

    // Moving within the Models column: provider unchanged → no re-fetch
    // (Ready stays as-is).
    app.handle_key_event(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE))
        .await
        .expect("switch focus to Models");
    app.handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
        .await
        .expect("move inside Models");
    assert!(
        matches!(
            model_list_state(&app, "openrouter"),
            crate::chat::ModelListState::Ready { .. }
        ),
        "只在 Models 栏内移动不得触发重新拉取"
    );

    // Moving to minimax within the Providers column: provider changed →
    // never fetched → Loading.
    app.handle_key_event(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE))
        .await
        .expect("switch focus back to Providers");
    app.handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
        .await
        .expect("move to next provider");

    assert_eq!(
        app.state
            .provider_dialog
            .as_ref()
            .and_then(|dialog| dialog.selected_provider_name()),
        Some("minimax")
    );
    assert!(
        model_list_state(&app, "minimax").is_loading(),
        "换到新 provider 应发起一次拉取"
    );
}

#[tokio::test]
async fn stale_loading_does_not_block_a_new_fetch() {
    let mut server = mockito::Server::new_async().await;
    let mock = server
        .mock("GET", "/v1/models")
        .expect(2)
        .with_status(200)
        .with_body(r#"{"data":[{"id":"m1"}]}"#)
        .create_async()
        .await;
    // Why the provider is `local`: see the same-shaped test above; the
    // config's api_base applies only when it matches `llm.provider`.
    let mut app = test_app_with_llm("local", "pin-me", &format!("{}/v1", server.url()));
    app.open_provider_selection_dialog();

    // Let the dialog-open fetch land normally first to free the in-flight
    // slot (otherwise the retry below is blocked by the slot cap and the
    // test becomes a race).
    let (session, outcome) = app.model_fetch_rx.recv().await.expect("首次拉取应回传");
    app.apply_model_fetch_outcome(session, outcome);
    assert!(app.state.model_fetch_inflight.is_empty());

    // Simulate "the task panicked and the outcome never arrives": state
    // stuck in Loading, past the backstop window.
    app.state.chat_state.set_model_list_state(
        "local",
        crate::chat::ModelListState::Loading {
            since: Instant::now() - (crate::chat::MODEL_LIST_STALE_AFTER + Duration::from_secs(1)),
        },
    );

    app.maybe_refresh_selected_provider(false);

    // The state is set synchronously: the "new task" timestamp is visible
    // immediately (no longer stale).
    let state = model_list_state(&app, "local");
    assert!(state.is_loading(), "重新拉起后仍是 Loading");
    assert!(
        !state.is_stale_loading(Instant::now()),
        "陈旧 Loading 必须能被重新拉起（时间戳应为新任务）"
    );

    // Wait for the retry to land before checking the request count, else
    // the assertion races ahead of HTTP — see the same-shaped note above.
    let (session, outcome) = app.model_fetch_rx.recv().await.expect("重试必须回传结果");
    app.apply_model_fetch_outcome(session, outcome);
    mock.assert_async().await;
}

#[test]
fn outcomes_from_a_previous_session_are_dropped() {
    let mut app = test_app_with_llm("openai-compatible", "pin-me", "http://127.0.0.1:1/v1");
    let stale_session = app.state.model_fetch_session;
    app.state.next_model_fetch_session(); // 模拟 `/new` 重建了会话

    let outcome = || crate::provider_service::ProviderModelFetchOutcome {
        provider: "openai-compatible".to_string(),
        result: Ok(vec![crate::chat::ModelInfo {
            id: "m1".to_string(),
            name: "m1".to_string(),
        }]),
    };

    app.apply_model_fetch_outcome(stale_session, outcome());
    assert!(
        !matches!(
            model_list_state(&app, "openai-compatible"),
            crate::chat::ModelListState::Ready { .. }
        ),
        "旧会话的结果不得写进新会话（否则会带着官方列表并在 TTL 内拒绝刷新）"
    );
    assert!(
        app.state.model_fetch_inflight.is_empty(),
        "被丢弃的结果同样要释放在飞名额"
    );

    // Control group: a same-generation outcome must land normally,
    // proving the assertions above are not vacuous.
    let current = app.state.model_fetch_session;
    app.apply_model_fetch_outcome(current, outcome());
    assert!(
        matches!(
            model_list_state(&app, "openai-compatible"),
            crate::chat::ModelListState::Ready { .. }
        ),
        "当代结果必须正常应用"
    );
}

#[tokio::test]
async fn pasted_multiline_text_is_queued_without_trimming() {
    let home = tempfile::tempdir().expect("temporary history HOME");
    let _home = EnvRestore::set("HOME", home.path());
    let mut app = test_app();
    app.state.chat_state.is_loading = true;
    for (text, submitted) in [(" \t中\r\n文\t ", " \t中\n文\t "), ("\t\r\n", "\t\n")] {
        app.state.chat_state.input.reset();
        app.handle_paste_event(text).expect("paste");
        app.submit_editing_input().await.expect("submit");
        assert_eq!(
            app.state
                .chat_state
                .pending_turns
                .back()
                .unwrap()
                .prompt
                .as_bytes(),
            submitted.as_bytes()
        );
    }
}

// ── /models switch dialog through the real dispatch ───────────────────────
// Env vars are process-global: each mutated var has exactly ONE owning
// test, via `EnvRestore` (HOME included — submitting records history).

fn models_test_config() -> Config {
    let mut config = Config::default();
    config.llm.models = vec![
        models_entry(
            "zai",
            "glm-5",
            Some("XIAOO_TEST_MODELS_KEY_SET"),
            Some("https://open.bigmodel.cn/api/paas/v4"),
        ),
        models_entry(
            "deepseek",
            "deepseek-chat",
            Some("XIAOO_TEST_MODELS_KEY_SET"),
            Some("https://api.deepseek.com/v1"),
        ),
    ];
    config.llm.provider = "zai".to_string();
    config.llm.model = "glm-5".to_string();
    config.llm.api_key_env = Some("XIAOO_TEST_MODELS_KEY_SET".to_string());
    config.llm.api_base = "https://open.bigmodel.cn/api/paas/v4".to_string();
    config
}

async fn submit_models_command(app: &mut App) {
    app.state.chat_state.input = crate::input::Input::from("/models");
    // Two Enters cover both cases: completion + submit, or direct submit
    // while loading (menu suppressed).
    for _ in 0..2 {
        app.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .expect("dispatch Enter for /models");
    }
}

#[tokio::test]
async fn models_command_opens_dialog_and_esc_cancels_without_persisting() {
    let home = tempfile::tempdir().expect("temporary history HOME");
    let _home = EnvRestore::set("HOME", home.path());
    let mut app = test_app_with_llm_config(
        models_test_config(),
        PathBuf::from("/nonexistent/endside-test-config.toml"),
    );

    submit_models_command(&mut app).await;

    let dialog = app.state.models_dialog.as_ref().expect("对话框应打开");
    assert!(matches!(
        app.state.input_mode,
        crate::app_state::InputMode::ModelSelection
    ));
    assert_eq!(dialog.entries.len(), 2, "config 的两条目都要列出");
    assert_eq!(dialog.selected, 0, "预选当前激活模型（entry 0）");
    assert_eq!(dialog.entries[0].model, "glm-5");
    assert_eq!(dialog.entries[1].model, "deepseek-chat");
    assert_eq!(app.state.chat_state.input.value(), "", "提交后输入框清空");

    app.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
        .await
        .expect("cancel dialog");

    assert!(app.state.models_dialog.is_none(), "Esc 必须关闭对话框");
    assert!(matches!(
        app.state.input_mode,
        crate::app_state::InputMode::Editing
    ));
    assert_eq!(app.state.agent_config.llm.provider, "zai", "取消不得改配置");
}

#[tokio::test]
async fn models_command_is_rejected_without_entries_or_while_loading() {
    let home = tempfile::tempdir().expect("temporary history HOME");
    let _home = EnvRestore::set("HOME", home.path());

    // Flat-only default config: no dialog, a guidance note instead.
    let mut app = test_app();
    submit_models_command(&mut app).await;
    assert!(app.state.models_dialog.is_none(), "无条目时不得弹窗");
    let last = app.state.chat_state.messages.last().expect("应有提示消息");
    assert_eq!(last.role, crate::chat::MessageRole::System);
    assert!(
        last.content.contains("[[llm.models]]"),
        "提示应说明没有 [[llm.models]] 条目，实际: {}",
        last.content
    );

    // While a task runs: the shared control-command rejection.
    let mut app = test_app();
    app.state.chat_state.is_loading = true;
    submit_models_command(&mut app).await;
    assert!(
        app.state.models_dialog.is_none(),
        "任务运行中不得打开切换对话框"
    );
    let last = app.state.chat_state.messages.last().expect("应有拒绝提示");
    assert!(
        last.content.contains("当前任务仍在运行"),
        "与其它控制命令共用 is_loading 拒绝文案，实际: {}",
        last.content
    );
}

#[tokio::test]
async fn models_dialog_enter_persists_switch_end_to_end() {
    let home = tempfile::tempdir().expect("temporary history HOME");
    let _home = EnvRestore::set("HOME", home.path());
    let _key = EnvRestore::set("XIAOO_TEST_MODELS_KEY_SET", "sk-test");
    // persist reloads from disk, so a real config file is needed.
    let config_dir = tempfile::tempdir().expect("temporary config dir");
    let config_path = config_dir.path().join("config.toml");
    let config = models_test_config();
    config
        .save_to(&config_path)
        .expect("预写 config 到临时文件");
    let mut app = test_app_with_llm_config(config, config_path.clone());

    submit_models_command(&mut app).await;
    app.handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
        .await
        .expect("move down");
    app.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .expect("apply selection");

    assert!(app.state.models_dialog.is_none(), "应用后关闭对话框");
    assert!(matches!(
        app.state.input_mode,
        crate::app_state::InputMode::Editing
    ));
    assert_eq!(app.state.agent_config.llm.provider, "deepseek");
    assert_eq!(app.state.agent_config.llm.model, "deepseek-chat");
    assert_eq!(
        app.state.agent_config.llm.models[0].model, "deepseek-chat",
        "match-or-insert：所选条目提升到 entry 0"
    );
    assert_eq!(
        app.state.agent_config.llm.models[1].model, "glm-5",
        "原激活条目降为休眠，不得丢失"
    );
    assert_eq!(app.state.status_panel.provider_name, "deepseek");
    assert_eq!(app.state.status_panel.model_name, "deepseek-chat");
    let last = app.state.chat_state.messages.last().expect("应有切换提示");
    assert_eq!(last.role, crate::chat::MessageRole::System);
    assert!(
        last.content.contains("模型已切换为 deepseek/deepseek-chat"),
        "实际: {}",
        last.content
    );

    let reloaded = Config::load_from(&config_path).expect("重载临时 config");
    assert_eq!(reloaded.llm.models[0].model, "deepseek-chat");
    assert_eq!(reloaded.llm.models[1].model, "glm-5");
    assert_eq!(reloaded.llm.provider, "deepseek");
    assert_eq!(reloaded.llm.model, "deepseek-chat");
}

#[tokio::test]
async fn models_dialog_enter_on_missing_key_opens_api_key_dialog() {
    let home = tempfile::tempdir().expect("temporary history HOME");
    let _home = EnvRestore::set("HOME", home.path());
    let _key_missing = EnvRestore::unset("XIAOO_TEST_MODELS_KEY_MISSING");
    let mut config = models_test_config();
    config.llm.models[1].api_key_env = Some("XIAOO_TEST_MODELS_KEY_MISSING".to_string());
    let mut app = test_app_with_llm_config(
        config,
        PathBuf::from("/nonexistent/endside-test-config.toml"),
    );

    submit_models_command(&mut app).await;
    app.handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
        .await
        .expect("move down");
    app.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
        .await
        .expect("apply selection");

    let dialog = app
        .state
        .api_key_dialog
        .as_ref()
        .expect("应弹出 API key 对话框");
    assert_eq!(dialog.provider, "deepseek");
    assert_eq!(dialog.model, "deepseek-chat");
    assert!(
        app.state.models_dialog.is_none(),
        "模型对话框已让位于 key 对话框"
    );
    // Nothing persisted until the key is validated.
    assert_eq!(app.state.agent_config.llm.provider, "zai");
    assert_eq!(app.state.status_panel.provider_name, "zai");
}

fn test_app_with_llm_config(config: Config, config_path: PathBuf) -> App {
    App::new_with_config(
        &config,
        config_path,
        PathBuf::from("/tmp/endside-test-workspace"),
        None,
    )
    .expect("App::new_with_config must build a headless test app")
}
