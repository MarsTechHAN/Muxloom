//! Modal bodies are laid out at fixed row offsets, but `centered_rect` shrinks
//! a modal to fit the terminal. Rendering a widget outside the frame buffer
//! panics and takes the whole dashboard down, so every modal is swept across
//! degenerate terminal sizes here.

use std::path::PathBuf;

use muxloom::{
    app::{
        App, BoardForm, BoardTab, ChannelChats, ChannelKeys, ChannelScan, ChannelStep,
        ChannelsForm, HelpForm, LaunchForm, Modal, PathPickerForm, PortForwardForm, ResumeForm,
        ScanState, SearchForm, SettingsForm,
    },
    channel::{ChannelBinding, ChannelKind, ChannelSet, Chat},
    config::{Config, State},
    model::{AgentKind, AgentSession, Target},
    port_forward::{PortForwardState, PortForwardSummary},
    runtime::Runtime,
    talk::{TalkAuthor, TalkKind, TalkMessage, TalkScope, TalkVoice},
    ui,
    worker::Worker,
};
use ratatui::{Terminal, backend::TestBackend};

fn make_app() -> App {
    let config = Config::default();
    let worker = Worker::start(Runtime::new(&config));
    let mut state = State::default();
    state.enabled_hosts.insert("local".into());
    let mut app = App::new(
        config,
        PathBuf::from("unused-config.toml"),
        state,
        PathBuf::from("unused-state.json"),
        vec![Target::local(), Target::ssh("very-long-gpu-machine-name")],
        worker,
    );
    app.sessions.push(AgentSession {
        id: "ad-codex-1-1-1".into(),
        target_id: "local".into(),
        kind: AgentKind::Codex,
        path: "/work/terminal".into(),
        label: "build".into(),
        created_at: 1,
        archived_at: None,
        dead: false,
        pid: Some(100),
        working: false,
        needs_attention: true,
        attention_reason: Some("approve".into()),
        recap: None,
        title: None,
        thread: None,
        parent: None,
        used_at: None,
        profile: None,
        profile_auto: false,
    });
    app.selected_session_id = Some("ad-codex-1-1-1".into());
    app
}

const SIZES: &[(u16, u16)] = &[
    (1, 1),
    (2, 2),
    (5, 2),
    (10, 3),
    (20, 5),
    (30, 8),
    (40, 10),
    (47, 27),
    (48, 28),
    (60, 4),
    (80, 6),
    (80, 8),
    (100, 12),
    (120, 40),
];

fn forward(id: u64, port: u16) -> PortForwardSummary {
    PortForwardSummary {
        id,
        target_id: "local".into(),
        session_id: "s".into(),
        folder: "/work".into(),
        remote_host: "127.0.0.1".into(),
        remote_port: port,
        local_port: port,
        state: PortForwardState::Active,
    }
}

fn port_forward_form(count: u64) -> PortForwardForm {
    PortForwardForm {
        target: Target::local(),
        session_id: "s".into(),
        folder: "/work".into(),
        remote_host: "127.0.0.1".into(),
        remote_port: String::new(),
        local_port: String::new(),
        detected_ports: vec![3000, 3001],
        active: (1..=count).map(|i| forward(i, 3000 + i as u16)).collect(),
        selected: 0,
        loading: false,
        error: Some("something went wrong while starting the tunnel".into()),
        detection_error: None,
    }
}

fn draw_with(modal: Option<Modal>, w: u16, h: u16) {
    let mut app = make_app();
    app.modal = modal;
    let backend = TestBackend::new(w, h);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
}

fn render_rows(modal: Option<Modal>, w: u16, h: u16) -> (App, Vec<String>) {
    let mut app = make_app();
    app.modal = modal;
    let backend = TestBackend::new(w, h);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let rows = (0..h)
        .map(|y| (0..w).map(|x| buffer[(x, y)].symbol()).collect::<String>())
        .collect();
    (app, rows)
}

fn render_text(modal: Option<Modal>, w: u16, h: u16) -> String {
    render_rows(modal, w, h).1.join("")
}

#[test]
fn no_modal_never_panics() {
    for (w, h) in SIZES {
        draw_with(None, *w, *h);
    }
}

#[test]
fn phone_mode_never_panics_across_sizes_and_modals() {
    for (w, h) in SIZES {
        for modal in [None, Some(Modal::Help(HelpForm::default()))] {
            let mut app = make_app();
            app.config.touch = "on".into();
            app.modal = modal;
            let backend = TestBackend::new(*w, *h);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        }
    }
}

#[test]
fn port_forward_modal_never_panics() {
    for (w, h) in SIZES {
        for count in [0u64, 1, 4, 12] {
            for selected in [0usize, 2, 3] {
                let mut form = port_forward_form(count);
                form.selected = selected;
                draw_with(Some(Modal::PortForward(form)), *w, *h);
            }
        }
    }
}

#[test]
fn channels_modal_never_panics() {
    // Every step of the wizard draws into the same frame at its own height —
    // the scan step asks for far more rows than the rest, because a QR code is
    // as wide as it is and cannot be wrapped — so all of them are swept.
    let code = muxloom::qr::encode("https://ilink.example/qr/0123456789abcdef").unwrap();
    for (w, h) in SIZES {
        for count in [0usize, 1, 5] {
            let set = ChannelSet {
                revision: 3,
                bindings: (0..count)
                    .map(|index| ChannelBinding {
                        id: format!("lark-{index}"),
                        kind: ChannelKind::Lark,
                        label: "phone".into(),
                        app_id: "cli_00000000000000".into(),
                        secret: "s".repeat(64),
                        route: "oc_0000000000000000000000000000".into(),
                        route_label: "a group with a very long name in it".into(),
                        preferred: index == 0,
                        ..ChannelBinding::default()
                    })
                    .collect(),
            };
            for step in [
                None,
                Some(ChannelStep::Pick { selected: 1 }),
                Some(ChannelStep::Scan(Box::new(ChannelScan {
                    state: ScanState::Asking,
                    ..ChannelScan::default()
                }))),
                Some(ChannelStep::Scan(Box::new(ChannelScan {
                    state: ScanState::Showing,
                    link: "https://ilink.example/qr/0123456789abcdef".into(),
                    code: Some(code.clone()),
                    ..ChannelScan::default()
                }))),
                Some(ChannelStep::Scan(Box::new(ChannelScan {
                    state: ScanState::Failed("WeChat said no".into()),
                    ..ChannelScan::default()
                }))),
                Some(ChannelStep::Keys(ChannelKeys {
                    app_id: "cli_00000000000000".into(),
                    secret: "s".repeat(64),
                    selected: 2,
                    borrowed: Some("/home/somebody/.cc-connect/config.toml".into()),
                    ..ChannelKeys::default()
                })),
                Some(ChannelStep::Chats(Box::default())),
                Some(ChannelStep::Chats(Box::new(ChannelChats {
                    found: Some(Vec::new()),
                    ..ChannelChats::default()
                }))),
                Some(ChannelStep::Chats(Box::new(ChannelChats {
                    found: Some(
                        (0..6)
                            .map(|index| Chat {
                                id: format!("oc_{index}"),
                                name: "a group with a rather long name on it".into(),
                                chat_mode: "group".into(),
                            })
                            .collect(),
                    ),
                    selected: 5,
                    ..ChannelChats::default()
                }))),
                Some(ChannelStep::Rename {
                    index: 0,
                    label: "the phone in my pocket".into(),
                }),
            ] {
                if count == 0 && matches!(step, Some(ChannelStep::Rename { .. })) {
                    continue;
                }
                let form = ChannelsForm {
                    set: set.clone(),
                    selected: count.saturating_sub(1),
                    step,
                    error: Some("Lark refused the message".into()),
                    note: Some("lark-0 is bound".into()),
                    reach: "On 2/3 machines".into(),
                    dirty: true,
                };
                draw_with(Some(Modal::Channels(form)), *w, *h);
            }
        }
    }
}

#[test]
fn the_lark_step_nobody_can_skip_has_a_code_on_it() {
    // The credentials step is the one screen every Lark binding goes through.
    // A code further in — behind an app that turns out to be in no chats — is
    // a code most people never lay eyes on, which is the same as not having
    // one.
    let form = ChannelsForm {
        step: Some(ChannelStep::Keys(ChannelKeys::default())),
        ..ChannelsForm::default()
    };
    let qr_rows = |w: u16, h: u16| -> (usize, String) {
        let mut app = make_app();
        app.modal = Some(Modal::Channels(form.clone()));
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer();
        let rows = (0..h)
            .filter(|&y| {
                (0..w).any(|x| {
                    let cell = &buffer[(x, y)];
                    cell.bg == ratatui::style::Color::Rgb(0, 0, 0)
                        || cell.bg == ratatui::style::Color::Rgb(255, 255, 255)
                })
            })
            .count();
        let text: String = (0..h)
            .flat_map(|y| (0..w).map(move |x| buffer[(x, y)].symbol()))
            .collect();
        (rows, text)
    };
    let (code_rows, drawn) = qr_rows(120, 44);
    assert!(code_rows >= 14, "no code was drawn, only {code_rows} rows");
    assert!(
        drawn.contains("open.feishu.cn/app"),
        "and the address is written out as well, for whoever would rather type"
    );

    // Even on a standard 30-row laptop terminal, adaptive quiet-zone + tight
    // modal spacing keeps the QR code visible.
    let (laptop_rows, _) = qr_rows(120, 30);
    assert!(
        laptop_rows >= 14,
        "code should fit on a 120x30 terminal, got {laptop_rows} rows"
    );

    // On a window with no room for one, there is simply no code — and the
    // address, which is the part that cannot be missing, is still there.
    let (cramped_rows, cramped) = qr_rows(120, 20);
    assert!(cramped.contains("open.feishu.cn/app"));
    assert_eq!(cramped_rows, 0);
}

#[test]
fn help_modal_never_panics() {
    for (w, h) in SIZES {
        draw_with(Some(Modal::Help(HelpForm::default())), *w, *h);
    }
}

#[test]
fn search_modal_never_panics() {
    for (w, h) in SIZES {
        // Finished, and part way through reading the fleet's histories: the
        // progress line is wider than the answer it replaces, so the narrow
        // terminals have to see it too.
        for reading in [None, Some((3, 157))] {
            let form = SearchForm {
                query: "needle".into(),
                submitted_query: "needle".into(),
                results: Vec::new(),
                result_rows: Vec::new(),
                selected: 0,
                loading: reading.is_some(),
                error: Some("machine unreachable".into()),
                edited_at: std::time::Instant::now(),
                reading,
            };
            draw_with(Some(Modal::Search(form)), *w, *h);
        }
    }
}

#[test]
fn settings_modal_never_panics() {
    for (w, h) in SIZES {
        // The host panel carries an install action per runtime the machine
        // lacks, so both the bare and the fully equipped machine are drawn.
        for (scope, missing) in [
            (muxloom::app::SettingsScope::Global, Vec::new()),
            (muxloom::app::SettingsScope::Host("gpu".into()), Vec::new()),
            (
                muxloom::app::SettingsScope::Host("gpu".into()),
                AgentKind::agents().collect(),
            ),
        ] {
            // Variables of both kinds, one long enough that it has to scroll
            // around the cursor at every width.
            let environment = vec![
                "HTTP_PROXY=http://proxy.example:8080".to_string(),
                format!("LONG={}", "x".repeat(200)),
                String::new(),
            ];
            let inherited = vec![("HTTP_PROXY".to_string(), "http://global:3128".to_string())];
            let template = SettingsForm {
                scope: scope.clone(),
                environment: environment.clone(),
                inherited: inherited.clone(),
                missing: missing.clone(),
                ..SettingsForm::default()
            };
            let rows = template.rows();
            let values: Vec<String> = rows
                .iter()
                .filter_map(|row| match row {
                    muxloom::app::SettingsRow::Field(label) => Some(format!("{label} value")),
                    _ => None,
                })
                .collect();
            let notes: Vec<String> = rows
                .iter()
                .filter_map(|row| match row {
                    muxloom::app::SettingsRow::Note(label) => Some(format!("{label} note")),
                    _ => None,
                })
                .collect();
            let focusable = rows
                .iter()
                .filter(|row| {
                    matches!(
                        row,
                        muxloom::app::SettingsRow::Field(_)
                            | muxloom::app::SettingsRow::Variable(_)
                            | muxloom::app::SettingsRow::Action(..)
                    )
                })
                .count();
            for selected in [0usize, 5, 9, focusable - 1] {
                let form = SettingsForm {
                    scope: scope.clone(),
                    selected: selected.min(focusable - 1),
                    values: values.clone(),
                    environment: environment.clone(),
                    inherited: inherited.clone(),
                    notes: notes.clone(),
                    missing: missing.clone(),
                    // Anywhere in the text, including past the end.
                    cursor: selected * 7,
                    error: Some("bad value".into()),
                };
                draw_with(Some(Modal::Settings(form)), *w, *h);
            }
        }
    }
}

#[test]
fn launch_and_picker_modals_never_panic() {
    for (w, h) in SIZES {
        let launch = LaunchForm {
            target: Target::local(),
            kind: AgentKind::Codex,
            path: "/some/very/long/path/that/keeps/going/on/and/on/forever".into(),
            label: "a fairly long label for the agent".into(),
            field: muxloom::app::LaunchField::Path,
            temporary: false,
            profile: None,
            profiles: Vec::new(),
        };
        draw_with(Some(Modal::Launch(launch.clone())), *w, *h);

        let picker = PathPickerForm {
            launch: launch.clone(),
            path: "/home/user".into(),
            directories: (0..40).map(|i| format!("folder-{i}")).collect(),
            query: String::new(),
            selected: 30,
            loading: false,
            error: Some("permission denied".into()),
        };
        draw_with(Some(Modal::PathPicker(picker)), *w, *h);

        let resume = ResumeForm {
            launch,
            candidates: Vec::new(),
            selected: 0,
            loading: false,
            error: Some("scan failed".into()),
            revive: None,
            query: String::new(),
            history_hits: Vec::new(),
            history_selected: 0,
            searched_query: String::new(),
            search_edited_at: None,
            history_loading: false,
        };
        draw_with(Some(Modal::Resume(resume)), *w, *h);
    }
}

/// A short terminal used to drop the launch form's value rows on the floor:
/// the captions rendered and the fields the user was typing into did not.
#[test]
fn launch_modal_keeps_its_fields_on_a_short_terminal() {
    for (w, h) in [(40u16, 10u16), (30, 8), (60, 5)] {
        let launch = LaunchForm {
            target: Target::local(),
            kind: AgentKind::Codex,
            path: "/work".into(),
            label: "build".into(),
            field: muxloom::app::LaunchField::Path,
            temporary: false,
            profile: None,
            profiles: Vec::new(),
        };
        let text = render_text(Some(Modal::Launch(launch)), w, h);
        assert!(
            text.contains("Dir /work"),
            "the focused directory field vanished at {w}x{h}: {text}"
        );
    }
}

/// The root split gave the content pane five rows before the footer got its
/// one, so on a short terminal the only on-screen list of keys was the first
/// thing dropped.
#[test]
fn footer_keeps_its_row_on_a_short_terminal() {
    for (w, h) in [(80u16, 6u16), (80, 8), (80, 9), (100, 12), (120, 40)] {
        let (_, rows) = render_rows(None, w, h);
        let footer = rows.last().unwrap();
        assert!(
            footer.contains("quit"),
            "the key hints vanished at {w}x{h}: {footer:?}"
        );
    }
}

/// A board with something on every tab, one message per scope plus a direct.
fn board_messages() -> Vec<TalkMessage> {
    let scopes = [
        (
            TalkScope::Global,
            TalkKind::Message,
            "the fleet can read this",
        ),
        (
            TalkScope::Machine {
                machine: "mars".into(),
            },
            TalkKind::Note,
            "a note left on this machine for whoever comes next",
        ),
        (
            TalkScope::Path {
                machine: "mars".into(),
                path: "/work/terminal".into(),
            },
            TalkKind::Message,
            "a line long enough to run past the edge of a narrow board, and then some more",
        ),
        (
            TalkScope::Path {
                machine: "mars".into(),
                path: "/work/terminal".into(),
            },
            TalkKind::Direct,
            "meant for one session only",
        ),
    ];
    scopes
        .into_iter()
        .enumerate()
        .map(|(index, (scope, kind, text))| TalkMessage {
            id: format!("mars:{}", index + 1),
            origin: "mars".into(),
            seq: index as u64 + 1,
            ts: 1_760_000_000_000 + index as u64 * 60_000,
            scope,
            author: TalkAuthor {
                machine: "mars".into(),
                machine_label: "mars".into(),
                voice: TalkVoice {
                    session_id: Some("ad-claude-1".into()),
                    label: Some("review-bot".into()),
                    kind: Some("claude".into()),
                    human: false,
                    channel: None,
                    channel_quote: None,
                },
            },
            kind,
            to: None,
            reply_to: (index == 3).then(|| "mars:1".to_string()),
            text: text.into(),
        })
        .collect()
}

#[test]
fn board_modal_never_panics() {
    for (w, h) in SIZES {
        for tab in BoardTab::ORDER {
            for (expanded, composing) in [(false, false), (true, false), (true, true)] {
                let mut app = make_app();
                app.board.merge(board_messages());
                app.modal = Some(Modal::Board(BoardForm {
                    tab,
                    selected: Some("mars:3".into()),
                    expanded,
                    compose: composing.then(|| "half-written".to_string()),
                    error: Some("nothing to reply to".into()),
                    ..BoardForm::default()
                }));
                let backend = TestBackend::new(*w, *h);
                let mut terminal = Terminal::new(backend).unwrap();
                terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
            }
        }
    }
}

/// Clicking the unread chip opens the board, so the rectangle it is clickable
/// in has to be the one the chip was drawn in — and the footer packs its spans
/// from the left, so that is wherever the status and hints happen to end.
#[test]
fn the_board_chip_is_only_clickable_where_it_is_drawn() {
    for (w, h) in [(80u16, 8u16), (100, 12), (120, 40)] {
        let mut app = make_app();
        app.board.unread = app.board.merge(board_messages());
        let backend = TestBackend::new(w, h);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| ui::draw(frame, &mut app)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let chip = app
            .board_chip
            .unwrap_or_else(|| panic!("no chip registered at {w}x{h}"));
        let drawn: String = (chip.x..chip.x + chip.width)
            .map(|x| buffer[(x, chip.y)].symbol())
            .collect();
        assert_eq!(drawn.trim(), "● 4 board", "at {w}x{h}");
    }
}

/// The banner was registered as clickable at a fixed offset into the header,
/// which on a squeezed header pointed at a row the alert was never drawn on.
#[test]
fn attention_banner_is_only_clickable_where_it_is_drawn() {
    for (w, h) in [(80u16, 6u16), (80, 8), (80, 10), (100, 12), (120, 40)] {
        let (app, rows) = render_rows(None, w, h);
        let banner = app
            .attention_banner
            .unwrap_or_else(|| panic!("no banner registered at {w}x{h}"));
        assert!(
            rows[banner.y as usize].contains("INPUT REQUIRED"),
            "the banner rect at row {} holds {:?} at {w}x{h}",
            banner.y,
            rows[banner.y as usize]
        );
    }
}
