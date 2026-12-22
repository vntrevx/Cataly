use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::Duration;

use winsafe::{self as win, co, gui, prelude::*};

use super::onboarding::{
    Completion, DIAGNOSE_LIMIT, Event, Guide, Mode, RECOVER_LIMIT, REMOVE_LIMIT, STOP_LIMIT,
    Session,
};
use crate::status::{Action, Report};

#[path = "monitor.rs"]
mod monitor;
use super::{ARGUMENTS, FIXTURE, INSTALL_LIMIT, Installation, Package, TIMEOUT, TITLE, install};
use crate::choices::{Menu, PAGE_SIZE, chat_menu, page_range};
use monitor::Monitor;

#[path = "surface.rs"]
mod surface;
use surface::{Label, brand, label, point, px};

static KOREAN: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    matches!(
        win::HKEY::CURRENT_USER.RegGetValue(
            Some(r"Control Panel\International"),
            Some("LocaleName"),
            co::RRF::RT_REG_SZ,
        ),
        Ok(win::RegistryValue::Sz(name)) if name.starts_with("ko-")
    )
});

fn tr<'a>(en: &'a str, ko: &'a str) -> &'a str {
    if *KOREAN { ko } else { en }
}

const TIMER: usize = 1;
const WIDTH: i32 = 680;
const HEIGHT: i32 = 548;
const FOOTER: i32 = 496;
const LEFT: i32 = 32;
const CONTENT: i32 = WIDTH - 2 * LEFT;
const LOG_LIMIT: usize = 16 * 1024;
const HIDDEN: co::WS = co::WS::CHILD;

fn overview(window: &gui::WindowMain) -> [gui::Label; 3] {
    let rows = [
        tr(
            "Choose an AI account\nSign in to ChatGPT or Claude, or use an existing OMP account.",
            "AI 계정 선택\nChatGPT나 Claude에 로그인하거나 기존 OMP 계정을 사용하세요.",
        ),
        tr(
            "Connect Discord\nWe’ll walk you through creating a bot and inviting it to your server.",
            "Discord 연결\n봇을 만들고 내 서버에 초대하는 방법을 차근차근 알려 드려요.",
        ),
        tr(
            "Check the connection\nSave your settings and see where to send your first message.",
            "연결 확인\n설정을 저장한 뒤 첫 메시지를 어디에 보내면 되는지 확인해요.",
        ),
    ];
    std::array::from_fn(|i| {
        let index = u8::try_from(i).unwrap_or_default();
        label(
            window,
            Label::Feature(index),
            rows.get(i).copied().unwrap_or_default(),
            (LEFT, 175 + i32::from(index) * 78),
            (CONTENT, 70),
        )
    })
}

fn options(values: &[(&str, &str, &str)]) -> Menu {
    values
        .iter()
        .map(|&(en, ko, value)| (tr(en, ko).into(), value.into()))
        .collect()
}

fn newer_setup(installed: &str, arguments: &str) -> bool {
    fn version(value: &str) -> Option<[u32; 3]> {
        let core = value.trim_start_matches('v').split('-').next()?;
        let mut parts = core.split('.');
        Some([
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        ])
    }
    let Some(tag) = arguments
        .strip_prefix("-Tag '")
        .and_then(|tag| tag.strip_suffix('\''))
    else {
        return false;
    };
    matches!((version(installed), version(tag)), (Some(old), Some(new)) if new > old)
}

#[test]
fn every_waiting_stage_has_an_outer_bound_and_timeouts_offer_no_retry() {
    for stage in [
        Stage::Checking { recover: false },
        Stage::Checking { recover: true },
        Stage::Installing,
        Stage::Removing,
        Stage::Stopping,
    ] {
        assert!(stage.limit().is_some());
    }
    // Waiting for a person is never a timeout.
    for stage in [
        Stage::Connecting,
        Stage::ClaudeCode,
        Stage::ConfirmRemoval,
        Stage::PlainPrompt,
        Stage::Apply,
        Stage::TimedOut,
    ] {
        assert!(stage.limit().is_none());
    }
    assert!(Stage::Installing.limit() > Some(INSTALL_LIMIT));
    assert!(Stage::TimedOut == Stage::after_install_error(TIMEOUT, true));
    let held = "OMP preparation failed with status 6: Select a compatible OMP";
    assert!(Stage::Connect == Stage::after_install_error(held, true));
    assert!(Stage::InstallFailed == Stage::after_install_error(held, false));
    let other = "OMP preparation failed with status 1: Select a compatible OMP";
    assert!(Stage::InstallFailed == Stage::after_install_error(other, true));
}

#[test]
fn offers_an_update_only_for_a_newer_release() {
    assert!(newer_setup("0.2.9", "-Tag 'v0.2.19'"));
    assert!(!newer_setup("0.2.19", "-Tag 'v0.2.19'"));
    assert!(!newer_setup("0.3.0", "-Tag 'v0.2.19'"));
    assert!(!newer_setup("0.2.18", "-NoPath -From 'fixture'"));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Checking { recover: bool },
    Report(Report),
    Absent,
    ConfirmRemoval,
    Removing,
    RemovalFailed,
    Removed,
    Install,
    Installing,
    InstallFailed,
    TimedOut,
    Connect,
    Connecting,
    Choice,
    PlainPrompt,
    SecretPrompt,
    ClaudeCode,
    Apply,
    Acknowledge,
    CodexRequired,
    ConnectFailed,
    Unconfirmed,
    Finish,
    Stopping,
}

impl Stage {
    // Also bound time spent opening the installed files, spawning, and draining output.
    // The worker normally reports its own deadline first.
    fn limit(self) -> Option<Duration> {
        let budget = match self {
            Self::Checking { recover: false } => DIAGNOSE_LIMIT,
            Self::Checking { recover: true } => RECOVER_LIMIT,
            Self::Installing => INSTALL_LIMIT,
            Self::Removing => REMOVE_LIMIT,
            Self::Stopping => STOP_LIMIT,
            _ => return None,
        };
        Some(budget + STOP_LIMIT)
    }

    fn after_install_error(error: &str, existing: bool) -> Self {
        if error == TIMEOUT {
            Self::TimedOut
        } else if existing && error.starts_with("OMP preparation failed with status 6:") {
            Self::Connect
        } else {
            Self::InstallFailed
        }
    }

    fn failure_text(self) -> (&'static str, &'static str, &'static str, &'static str) {
        let (heading, hint) = match self {
            Self::TimedOut => (
                tr("Setup timed out", "설정 시간이 초과됐어요"),
                tr(
                    "Work may still be running. Wait for it to finish, then reopen Setup\nto check the result. Do not delete CatalyData.",
                    "아직 작업이 진행 중일 수 있어요. 작업이 끝난 뒤 이 프로그램을 다시 열어\n결과를 확인하세요. CatalyData는 지우지 마세요.",
                ),
            ),
            Self::InstallFailed => (
                tr("Installation stopped", "설치를 마치지 못했어요"),
                tr(
                    "Check the reason below and try again. Keep your CatalyData folder.",
                    "아래 원인을 확인하고 다시 시도하세요. 설정이 든 CatalyData 폴더는 지우지 마세요.",
                ),
            ),
            Self::Unconfirmed => (
                tr("Panel not confirmed", "상황판을 확인하지 못했어요"),
                tr(
                    "Cataly started, but we couldn't confirm the Discord panel. Check the details below.",
                    "Cataly는 실행 중이에요. 아래 내용을 확인하고 다시 연결하세요.",
                ),
            ),
            _ => (
                tr("Couldn’t connect", "연결을 마치지 못했어요"),
                tr(
                    "Cataly is still installed. Check the details below and try again.",
                    "Cataly는 설치된 상태예요. 아래 원인을 확인한 뒤 다시 시도하세요.",
                ),
            ),
        };
        let action = if self == Self::TimedOut {
            ""
        } else {
            tr("&Retry", "다시 시도")
        };
        (heading, hint, action, tr("Close", "닫기"))
    }

    fn can_connect(self) -> bool {
        matches!(
            self,
            Self::Connect | Self::ConnectFailed | Self::Unconfirmed
        )
    }
}

struct Wizard {
    monitor: Monitor,
    package: Package,
    uninstall_requested: bool,
    claude_pending: bool,
    home: Option<String>,
    steps: [gui::Label; 3],
    heading: gui::Label,
    status: gui::Label,
    overview: [gui::Label; 3],
    activity: gui::Edit,
    progress: gui::ProgressBar,
    caption: gui::Label,
    field_name: gui::Label,
    token_steps: gui::Label,
    choices: gui::RadioGroup,
    previous: gui::Button,
    more: gui::Button,
    page: usize,
    models: Vec<String>,
    menu: Menu,
    plain: gui::Edit,
    secret: gui::Edit,
    sign_in: gui::CheckBox,
    link: gui::Button,
    update: gui::Button,
    close: gui::Button,
    action: gui::Button,
    stage: Stage,
    installer: Option<Receiver<Installation>>,
    installed: Option<Installation>,
    session: Option<Session>,
    log: String,
    notice: String,
    guide: Option<Guide>,
    completion: Option<Completion>,
    fault: Option<&'static str>,
}

impl Wizard {
    fn new(window: &gui::WindowMain, uninstall_requested: bool) -> Self {
        brand(window);
        let choices = gui::RadioGroup::new(
            window,
            &std::array::from_fn::<_, PAGE_SIZE, _>(|i| gui::RadioButtonOpts {
                position: point(LEFT, 175 + i32::try_from(i).unwrap_or_default() * 54),
                size: point(CONTENT, 50),
                window_style: HIDDEN,
                ..Default::default()
            }),
        );
        for radio in choices.iter() {
            surface::style_card(radio);
        }
        let link = button(window, 32, 188, 244, 38, false);
        Self {
            monitor: Monitor::new(window),
            package: Package::Tagged,
            uninstall_requested,
            claude_pending: false,
            home: None,
            steps: [
                label(window, Label::Step(1), "", (200, 17), (100, 34)),
                label(window, Label::Step(2), "", (369, 17), (116, 34)),
                label(window, Label::Step(3), "", (555, 17), (110, 34)),
            ],
            heading: label(window, Label::Heading, "", (LEFT, 78), (CONTENT, 40)),
            status: label(window, Label::Hint, "", (LEFT, 122), (CONTENT, 52)),
            overview: overview(window),
            activity: gui::Edit::new(
                window,
                gui::EditOpts {
                    position: point(LEFT, 243),
                    width: px(CONTENT),
                    height: px(148),
                    control_style: co::ES::MULTILINE | co::ES::AUTOVSCROLL | co::ES::READONLY,
                    window_style: HIDDEN | co::WS::TABSTOP | co::WS::VSCROLL,
                    ..Default::default()
                },
            ),
            progress: gui::ProgressBar::new(
                window,
                gui::ProgressBarOpts {
                    position: point(LEFT, 177),
                    size: point(CONTENT, 5),
                    window_style: HIDDEN,
                    ..Default::default()
                },
            ),
            caption: label(window, Label::Caption, "", (LEFT, 446), (340, 32)),
            menu: Menu::new(),
            models: Vec::new(),
            choices,
            page: 0,
            previous: button(window, 355, 446, 132, 32, false),
            more: button(window, 495, 446, 153, 32, false),
            token_steps: label(
                window,
                Label::Hint,
                tr(
                    "1.  Choose New Application → Create, or open your app.\n2.  Go to Bot → Reset Token → Copy. Come back here.",
                    "1.  New Application → Create를 누르거나 기존 앱을 여세요.\n2.  Bot → Reset Token → Copy를 누른 뒤 이 창으로 돌아오세요.",
                ),
                (LEFT, 244),
                (CONTENT, 58),
            ),
            field_name: label(window, Label::Caption, "", (LEFT, 310), (CONTENT, 28)),
            plain: edit(window, co::ES::AUTOHSCROLL),
            secret: edit(window, co::ES::AUTOHSCROLL | co::ES::PASSWORD),
            sign_in: gui::CheckBox::new(
                window,
                gui::CheckBoxOpts {
                    text: tr(
                        "Start Cataly when I sign in to Windows",
                        "Windows에 로그인할 때 Cataly 자동 실행",
                    ),
                    position: point(LEFT, 427),
                    size: point(480, 32),
                    window_style: HIDDEN | co::WS::TABSTOP | co::WS::GROUP,
                    ..Default::default()
                },
            ),
            link,
            update: button(window, LEFT, FOOTER, 242, 38, false),
            close: button(window, WIDTH - LEFT - 341, FOOTER, 148, 38, false),
            action: button(window, WIDTH - LEFT - 181, FOOTER, 181, 38, true),
            stage: Stage::Install,
            installer: None,
            installed: None,
            session: None,
            log: String::new(),
            notice: String::new(),
            guide: None,
            completion: None,
            fault: None,
        }
    }

    fn initialize(&mut self) -> win::AnyResult<()> {
        self.plain.limit_text(Some(1024));
        self.secret.limit_text(Some(1024));
        self.previous
            .hwnd()
            .SetWindowText(tr("Previous", "이전 목록"))?;
        self.more
            .hwnd()
            .SetWindowText(tr("More options", "다른 선택지 보기"))?;
        if FIXTURE {
            self.screen(Stage::Install)?;
            self.action.hwnd().SetFocus();
            Ok(())
        } else {
            self.check(false)
        }
    }

    fn labels(&self, stage: Stage) -> (&'static str, &'static str, &'static str, &'static str) {
        let close = tr("Close", "닫기");
        match stage {
            Stage::Checking { recover } => (
                if recover {
                    tr("Recovering Cataly", "Cataly를 복구하고 있어요")
                } else {
                    tr("Checking this PC", "이 PC의 상태를 확인하고 있어요")
                },
                tr(
                    "Checking the installation and saved settings…",
                    "설치 파일과 저장된 설정을 확인하고 있어요.",
                ),
                "",
                if recover { "" } else { close },
            ),
            Stage::Report(_) => ("", "", tr("Check again", "다시 검사"), close),
            Stage::Absent => (
                tr("Cataly is not installed", "설치된 Cataly가 없어요"),
                tr(
                    "No program was removed. Your saved data was not changed.",
                    "제거할 프로그램이 없어요. 기존 데이터는 변경하지 않았어요.",
                ),
                "",
                close,
            ),
            Stage::ConfirmRemoval => (
                tr("Uninstall Cataly?", "Cataly를 제거할까요?"),
                tr(
                    "Stop Cataly and remove the program, shortcut and sign-in startup.\nIf work is in progress, removal will wait until you try again.",
                    "Cataly를 종료하고 프로그램, 바로가기, 로그인 자동 실행을 제거해요.\n작업 중이면 강제로 종료하지 않으며 나중에 다시 시도할 수 있어요.",
                ),
                tr("&Cancel", "취소"),
                "",
            ),
            Stage::Removing => (
                tr("Removing Cataly", "Cataly 제거 중"),
                tr(
                    "Waiting for a safe shutdown. Keep this window open.",
                    "안전하게 종료하는 중이에요. 이 창을 열어 두세요.",
                ),
                "",
                "",
            ),
            Stage::RemovalFailed => (
                tr("Removal wasn’t completed", "제거를 마치지 못했어요"),
                tr(
                    "Finish any active work, then check again. If files are damaged,\nrepair the installation first. Do not delete CatalyData.",
                    "실행 중인 작업을 마친 뒤 다시 검사하세요. 파일이 손상됐다면\n설치 복구를 먼저 진행하세요. CatalyData는 지우지 마세요.",
                ),
                tr("Check &again", "다시 검사"),
                close,
            ),
            Stage::Removed => (
                tr("Finishing removal", "제거 마무리 중"),
                tr(
                    "This window will close to release the program files.\nWindows will show the result after cleanup.",
                    "프로그램 파일을 정리할 수 있도록 잠시 후 창이 닫혀요.\n정리가 끝나면 결과를 알려 드려요.",
                ),
                "",
                close,
            ),
            Stage::Install => (
                tr(
                    "Chat with your AI in Discord",
                    "Discord에서 내 AI와 대화하세요",
                ),
                tr(
                    "Install for this Windows account. You’ll need internet access.\nNo administrator access or developer tools needed.",
                    "인터넷에 연결된 이 Windows 계정에 설치해요.\n관리자 권한이나 개발 도구는 필요 없어요.",
                ),
                tr("&Install", "설치"),
                tr("Cancel", "취소"),
            ),
            Stage::Installing => (
                tr("Installing Cataly", "Cataly를 설치하고 있어요"),
                tr(
                    "Checking the release signature and installing for your Windows account. Keep this window open.",
                    "설치 파일의 서명을 확인하고 내 Windows 계정에 설치해요. 창을 열어 두세요.",
                ),
                "",
                "",
            ),
            stage => self.connection_labels(stage),
        }
    }

    fn connection_labels(
        &self,
        stage: Stage,
    ) -> (&'static str, &'static str, &'static str, &'static str) {
        let close = tr("Close", "닫기");
        let stop = tr("Stop setup", "설정 중단");
        match stage {
            Stage::Connect => (
                tr("Cataly is installed", "Cataly가 설치되어 있어요"),
                tr(
                    "Connect your AI account and Discord bot to start chatting.\nTo continue later, open Cataly from the Start menu.",
                    "AI 계정과 Discord 봇을 연결하면 대화를 시작할 수 있어요.\n나중에 계속하려면 시작 메뉴에서 Cataly를 여세요.",
                ),
                tr("&Connect accounts", "계정 연결"),
                tr("Skip for now", "나중에"),
            ),
            Stage::Connecting => (
                tr("Connecting to Discord", "연결을 준비하고 있어요"),
                tr(
                    "Keep this window open. We’ll let you know if we need your help.",
                    "이 창을 열어 두세요. 필요한 작업이 있으면 알려 드릴게요.",
                ),
                "",
                stop,
            ),
            Stage::ClaudeCode => (
                tr("Finish signing in to Claude", "Claude 로그인 완료하기"),
                tr(
                    "Continue in your browser. If it can’t return to Setup, paste the final\nredirect URL or authorization code below. Never enter your password.",
                    "브라우저에서 로그인을 마치세요. 자동으로 돌아오지 않으면 마지막\n주소 또는 인증 코드를 아래에 붙여 넣으세요. 비밀번호는 입력하지 마세요.",
                ),
                tr("&Submit code", "코드 보내기"),
                stop,
            ),
            Stage::Choice | Stage::PlainPrompt | Stage::SecretPrompt | Stage::Acknowledge => (
                tr("Connect Discord", "Discord 연결"),
                "",
                tr("&Continue", "다음"),
                stop,
            ),
            Stage::CodexRequired => (
                tr(
                    "Voice needs Codex CLI",
                    "음성 통화에는 Codex CLI가 필요해요",
                ),
                tr(
                    "Install Codex CLI, then check again. Skip voice changes to keep your current settings.",
                    "설치 방법을 보고 Codex CLI를 설치한 뒤 다시 확인하세요. 음성 설정만 건너뛸 수도 있어요.",
                ),
                tr("&Check again", "다시 확인"),
                stop,
            ),
            Stage::Apply => (
                tr("Review your settings", "저장할 설정을 확인하세요"),
                tr(
                    "Saving starts Cataly in the background. Chat uses your chosen account.",
                    "저장하면 Cataly가 실행돼요. 채팅은 선택한 계정의 사용량을 써요.",
                ),
                tr("&Apply", "저장하고 시작"),
                stop,
            ),
            Stage::Finish if self.home.is_some() => (
                tr("Chat is ready", "대화 준비가 끝났어요"),
                self.result_text(),
                tr("&Open chat", "대화방 열기"),
                close,
            ),
            Stage::Finish => (
                tr("Discord panel connected", "Discord 상황판이 연결됐어요"),
                self.result_text(),
                tr("&Finish", "마침"),
                "",
            ),
            Stage::Stopping => (
                tr("Stopping setup", "설정을 중단하고 있어요"),
                tr("Saved changes are kept.", "저장한 내용은 유지돼요."),
                "",
                "",
            ),
            stage => stage.failure_text(),
        }
    }

    fn result_text(&self) -> &'static str {
        if self.notice.lines().any(|s| s.starts_with("Chat ready:")) {
            tr(
                "Chat is ready. Send a message in your home channel (usually #cataly). The panel is for status only.",
                "채팅할 준비가 됐어요. 대화방(보통 #cataly)에 말을 걸어 보세요. 상황판은 상태를 보는 곳이에요.",
            )
        } else if self
            .notice
            .lines()
            .any(|s| s.starts_with("Chat unavailable:"))
        {
            tr(
                "Discord panel connected. Chat is off. Reopen Setup to turn it on.",
                "Discord 상황판만 연결됐어요. 채팅을 켜려면 설치 프로그램을 다시 열어 주세요.",
            )
        } else {
            tr(
                "Discord panel connected. Chat is not confirmed yet. Check the details below.",
                "Discord 상황판은 연결됐지만 아직 채팅 준비를 확인하지 못했어요. 아래 내용을 확인하세요.",
            )
        }
    }

    fn screen(&mut self, stage: Stage) -> win::AnyResult<()> {
        let (heading, status, action, close) = self.labels(stage);
        let current = match stage {
            Stage::Install
            | Stage::Installing
            | Stage::InstallFailed
            | Stage::TimedOut
            | Stage::Checking { .. } => 0,
            Stage::Finish
            | Stage::Unconfirmed
            | Stage::Report(_)
            | Stage::Absent
            | Stage::ConfirmRemoval
            | Stage::Removing
            | Stage::Removed
            | Stage::RemovalFailed => 2,
            _ => 1,
        };
        self.stage = stage;
        for (i, (step, title)) in self
            .steps
            .iter()
            .zip([
                tr("Install", "설치"),
                tr("Connect", "연결"),
                tr("Check", "확인"),
            ])
            .enumerate()
        {
            let marker = match i.cmp(&current) {
                std::cmp::Ordering::Less => "✓ ",
                std::cmp::Ordering::Equal => "• ",
                std::cmp::Ordering::Greater => "",
            };
            surface::set(step, &format!("{marker}{title}"))?;
            show(
                step.hwnd(),
                !matches!(
                    stage,
                    Stage::Report(_)
                        | Stage::Absent
                        | Stage::ConfirmRemoval
                        | Stage::Removing
                        | Stage::Removed
                        | Stage::RemovalFailed
                ),
            );
        }
        surface::set(&self.heading, heading)?;
        surface::set(&self.status, status)?;
        show(self.heading.hwnd(), true);
        show(self.status.hwnd(), true);
        self.action.hwnd().SetWindowText(action)?;
        self.close.hwnd().SetWindowText(close)?;
        self.update.hwnd().SetWindowText(match stage {
            Stage::CodexRequired => tr("&Skip voice changes", "음성 설정 건너뛰기"),
            Stage::ConfirmRemoval => tr("&Uninstall Cataly", "Cataly 제거"),
            Stage::InstallFailed => tr("Check this &PC", "설치 상태 다시 검사"),
            _ => tr("&Get latest version", "최신 버전 설치"),
        })?;
        self.monitor.reset();
        self.refresh_controls(!action.is_empty(), !close.is_empty());
        self.present_monitor()?;
        self.update_link()
    }

    fn refresh_controls(&self, show_action: bool, show_close: bool) {
        let stage = self.stage;
        show(self.action.hwnd(), show_action);
        self.action.hwnd().EnableWindow(show_action);
        show(self.close.hwnd(), show_close);
        show(
            self.update.hwnd(),
            stage.can_connect()
                || matches!(stage, Stage::CodexRequired | Stage::ConfirmRemoval)
                || (stage == Stage::InstallFailed && !FIXTURE),
        );
        for row in &self.overview {
            show(row.hwnd(), matches!(stage, Stage::Install | Stage::Connect));
        }
        let busy = matches!(
            stage,
            Stage::Installing
                | Stage::Connecting
                | Stage::Stopping
                | Stage::Checking { .. }
                | Stage::Removing
        );
        self.progress
            .set_marquee(busy && stage != Stage::Installing);
        show(self.progress.hwnd(), busy);
        show(
            self.activity.hwnd(),
            matches!(
                stage,
                Stage::InstallFailed
                    | Stage::RemovalFailed
                    | Stage::Connecting
                    | Stage::Apply
                    | Stage::CodexRequired
                    | Stage::ConnectFailed
                    | Stage::Unconfirmed
                    | Stage::Finish
            ) && !self.log.is_empty(),
        );
        for hwnd in [
            self.plain.hwnd(),
            self.secret.hwnd(),
            self.token_steps.hwnd(),
            self.field_name.hwnd(),
        ] {
            show(hwnd, false);
        }
        show(self.sign_in.hwnd(), stage.can_connect());
        for radio in self.choices.iter() {
            show(radio.hwnd(), false);
        }
        for hwnd in [self.previous.hwnd(), self.more.hwnd(), self.caption.hwnd()] {
            show(hwnd, false);
        }
    }

    fn update_link(&self) -> win::AnyResult<()> {
        let label = if self.stage == Stage::Finish {
            tr("Open Discord Panel", "Discord 상황판 열기")
        } else if self.stage == Stage::CodexRequired {
            tr("Codex installation guide", "Codex 설치 방법")
        } else if self.stage == Stage::Stopping {
            ""
        } else {
            match &self.guide {
                Some(Guide::Portal) => tr("Discord Developer Portal", "Discord 봇 만들기"),
                Some(Guide::Invite(_)) => tr("Invite bot", "내 서버에 봇 초대"),
                None => "",
            }
        };
        self.link.hwnd().SetWindowText(label)?;
        show(self.link.hwnd(), !label.is_empty());
        Ok(())
    }

    fn link_url(&self) -> Option<&str> {
        if self.stage == Stage::CodexRequired {
            return Some("https://developers.openai.com/codex/cli/");
        }
        if self.stage == Stage::Finish {
            if let Some(Completion::Panel(url)) = &self.completion {
                return Some(url);
            }
            None
        } else {
            self.guide.as_ref().map(Guide::url)
        }
    }

    fn action(&mut self) -> win::AnyResult<bool> {
        match self.stage {
            Stage::Install | Stage::InstallFailed => self.begin_install()?,
            Stage::Report(report) => match report.action() {
                Action::Install => self.offer_install(Package::Latest)?,
                Action::Remove => self.offer_removal()?,
                Action::Recover => self.check(true)?,
                Action::Recheck => self.check(false)?,
                Action::Configure => self.offer_connection()?,
            },
            Stage::Connect | Stage::ConnectFailed | Stage::Unconfirmed => self.connect()?,
            Stage::Choice => {
                let range = page_range(self.menu.len(), self.page);
                let Some((_, value)) = self
                    .choices
                    .selected_index()
                    .and_then(|slot| range.clone().nth(slot))
                    .and_then(|index| self.menu.get(index))
                else {
                    return Ok(false);
                };
                let answer = value.clone();
                self.menu.clear();
                self.send_answer(answer)?;
            }
            Stage::PlainPrompt | Stage::SecretPrompt | Stage::ClaudeCode => self.answer()?,
            Stage::Apply => self.send_answer("y".into())?,
            Stage::Acknowledge => self.send_answer(String::new())?,
            Stage::CodexRequired => self.send_answer("retry".into())?,
            Stage::Finish | Stage::ConfirmRemoval => return Ok(true),
            Stage::RemovalFailed => self.check(false)?,
            Stage::Absent
            | Stage::Removing
            | Stage::Removed
            | Stage::Installing
            | Stage::Connecting
            | Stage::Checking { .. }
            | Stage::Stopping
            | Stage::TimedOut => {}
        }
        Ok(false)
    }

    fn offer_removal(&mut self) -> win::AnyResult<()> {
        if (self.monitor.version.is_some() || self.stage == Stage::Report(Report::Retiring))
            && self.session.is_none()
        {
            self.installed = None;
            self.guide = None;
            self.screen(Stage::ConfirmRemoval)?;
            // IDOK/Enter must cancel. Only the explicit Uninstall button may start removal.
            self.action.hwnd().SetFocus();
        }
        Ok(())
    }

    fn remove(&mut self, purge: bool) -> win::AnyResult<()> {
        self.log.clear();
        self.screen(Stage::Removing)?;
        self.heading.hwnd().GetParent()?.SetFocus();
        match Session::start(Mode::Remove { purge }) {
            Ok(session) => self.session = Some(session),
            Err(err) => self.finish_removal(Err(err.to_string()))?,
        }
        Ok(())
    }

    fn finish_removal(&mut self, result: Result<(), String>) -> win::AnyResult<()> {
        self.session = None;
        if let Err(err) = &result {
            self.append_log(err);
            self.redraw_log()?;
            self.screen(Stage::RemovalFailed)?;
            self.action.hwnd().SetFocus();
        } else {
            self.screen(Stage::Removed)?;
        }
        self.installed = Some(result.map(|()| String::new()));
        Ok(())
    }

    fn begin_install(&mut self) -> win::AnyResult<()> {
        self.guide = None;
        self.log.clear();
        let prepare = !FIXTURE && self.monitor.prepare.is_checked();
        let package = self.package;
        self.monitor.prepared = prepare;
        self.monitor.completed = false;
        let (sender, receiver) = mpsc::channel();
        let (finish, result) = mpsc::channel();
        match thread::Builder::new().spawn(move || {
            let _ = finish.send(install(Some(sender), prepare, package));
        }) {
            Ok(_) => {
                self.monitor.updates = Some(receiver);
                self.installer = Some(result);
                self.screen(Stage::Installing)?;
            }
            Err(err) => {
                self.complete_install(Err(format!("Cannot start the signed installer: {err}")))?;
            }
        }
        Ok(())
    }

    fn complete_install(&mut self, result: Installation) -> win::AnyResult<bool> {
        self.monitor.updates = None;
        let stage = match &result {
            Ok(_) if !FIXTURE => {
                self.monitor.completed = true;
                self.progress.set_position(100);
                if self.monitor.fresh.is_none() || self.package == Package::Latest {
                    self.installed = Some(result);
                    self.check(false)?;
                    return Ok(false);
                }
                Stage::Connect
            }
            Ok(_) => {
                self.installed = Some(result);
                // Preserve the fixture's install-only completion message.
                return Ok(true);
            }
            Err(error) => {
                self.log.clear();
                self.append_log(error);
                self.redraw_log()?;
                Stage::after_install_error(error, self.monitor.version.is_some())
            }
        };
        let select_omp = stage == Stage::Connect && result.is_err();
        self.installed = Some(result);
        self.screen(stage)?;
        if select_omp {
            self.sign_in.set_check(false);
            surface::set(
                &self.heading,
                tr(
                    "Choose a compatible OMP first",
                    "먼저 호환되는 OMP를 선택하세요",
                ),
            )?;
            surface::set(
                &self.status,
                tr(
                    "Connect Discord and apply your OMP choice to the installed version.\nThen reopen Setup to retry the update.",
                    "Discord 연결에서 설치된 버전에 쓸 OMP를 선택해 저장하세요.\n그런 다음 설치 프로그램을 다시 열어 업데이트하세요.",
                ),
            )?;
        }
        if stage == Stage::TimedOut {
            self.close.hwnd().SetFocus();
        } else {
            self.action.hwnd().SetFocus();
        }
        Ok(false)
    }

    fn offer_connection(&mut self) -> win::AnyResult<()> {
        if matches!(self.stage, Stage::Report(_)) {
            // No flag leaves an existing registration alone. Never request one silently.
            self.sign_in.set_check(false);
            self.screen(Stage::Connect)?;
            self.sign_in.hwnd().SetFocus();
        }
        Ok(())
    }

    fn connect(&mut self) -> win::AnyResult<()> {
        self.menu.clear();
        self.models.clear();
        self.claude_pending = false;
        self.home = None;
        self.guide = None;
        self.completion = None;
        self.fault = None;
        self.log.clear();
        self.notice.clear();
        self.redraw_log()?;
        match Session::start(Mode::Connect {
            sign_in: self.sign_in.is_checked(),
        }) {
            Ok(session) => {
                self.session = Some(session);
                self.screen(Stage::Connecting)?;
                self.heading.hwnd().GetParent()?.SetFocus();
            }
            Err(err) => {
                self.complete_connect(Err(format!("Cannot start Discord setup: {err}")))?;
            }
        }
        Ok(())
    }

    fn answer(&mut self) -> win::AnyResult<()> {
        let edit = if matches!(self.stage, Stage::SecretPrompt | Stage::ClaudeCode) {
            &self.secret
        } else {
            &self.plain
        };
        let answer = edit.text()?;
        if self.stage == Stage::SecretPrompt
            && matches!(self.guide, Some(Guide::Portal))
            && answer.trim().is_empty()
        {
            surface::set(
                &self.caption,
                tr(
                    "Paste the token before continuing.",
                    "봇 토큰을 붙여 넣어 주세요.",
                ),
            )?;
            show(self.caption.hwnd(), true);
            edit.hwnd().SetFocus();
            return Ok(());
        }
        if answer.contains(['\r', '\n']) {
            surface::set(
                &self.status,
                tr("Enter your answer on one line.", "한 줄로 입력해 주세요."),
            )?;
            return Ok(());
        }
        edit.set_text("")?;
        if self.stage == Stage::ClaudeCode {
            let code = answer.trim();
            if !code.is_empty() {
                self.send_answer(format!("code:{code}"))?;
            }
            return Ok(());
        }
        self.send_answer(answer)
    }

    fn send_answer(&mut self, answer: String) -> win::AnyResult<()> {
        self.models.clear();
        let browser = match answer.as_str() {
            "login" => Some(tr(
                "Sign in to ChatGPT in your browser",
                "브라우저에서 ChatGPT 로그인",
            )),
            "login:anthropic" => Some(tr(
                "Sign in to Claude in your browser",
                "브라우저에서 Claude 로그인",
            )),
            _ => None,
        };
        if self
            .session
            .as_ref()
            .is_none_or(|session| !session.answer(answer))
        {
            self.append_log("Cataly closed before it could receive the answer.");
            self.redraw_log()?;
        }
        self.screen(Stage::Connecting)?;
        if let Some(title) = browser {
            surface::set(&self.heading, title)?;
            surface::set(
                &self.status,
                tr(
                    "Keep Setup open. We’ll check the models on your account after sign-in.",
                    "이 창을 열어 두세요. 로그인이 끝나면 사용할 수 있는 모델을 확인해요.",
                ),
            )?;
        }
        self.heading.hwnd().GetParent()?.SetFocus();
        Ok(())
    }

    fn choice(&mut self, question: &str, hint: &str, select: Option<usize>) -> win::AnyResult<()> {
        self.models.clear();
        self.guide = None;
        self.screen(Stage::Choice)?;
        surface::set(&self.heading, question)?;
        surface::set(&self.status, hint)?;
        self.page = 0;
        self.show_page(select)
    }

    fn show_page(&self, selected: Option<usize>) -> win::AnyResult<()> {
        let range = page_range(self.menu.len(), self.page);
        let pages = self.menu.len().div_ceil(PAGE_SIZE);
        for (slot, radio) in self.choices.iter().enumerate() {
            let option = range.clone().nth(slot).and_then(|i| self.menu.get(i));
            radio.select(selected == Some(slot) && option.is_some());
            if let Some((title, _)) = option {
                radio.hwnd().SetWindowText(title)?;
            }
            show(radio.hwnd(), option.is_some());
        }
        show(self.previous.hwnd(), self.page != 0);
        show(self.more.hwnd(), range.end < self.menu.len());
        if pages > 1 {
            surface::set(
                &self.caption,
                &format!(
                    "{} {} / {pages}",
                    tr("Choose one   ·   Page", "하나를 골라 주세요   ·   목록"),
                    self.page + 1
                ),
            )?;
        } else {
            surface::set(
                &self.caption,
                tr(
                    "Select an option, then choose Continue.",
                    "하나를 고른 뒤 ‘다음’을 눌러 주세요.",
                ),
            )?;
        }
        show(self.caption.hwnd(), true);
        if let Some(radio) = self.choices.iter().nth(selected.unwrap_or_default()) {
            radio.hwnd().SetFocus();
            // Focus is not consent to use a provider or process waiting messages.
            if selected.is_none() {
                radio.select(false);
            }
        }
        self.action
            .hwnd()
            .EnableWindow(self.choices.selected_index().is_some());
        Ok(())
    }

    fn omp_prompt(&mut self, text: &str) -> win::AnyResult<()> {
        self.append_log(text);
        self.menu = options(&[
            ("Set up OMP for chat", "채팅에 쓸 OMP 준비하기", "yes"),
            (
                "Skip OMP setup\nContinue with the Discord panel only.",
                "OMP 설정 건너뛰기\n채팅 없이 Discord 상황판만 연결해요.",
                "skip",
            ),
        ]);
        if text.starts_with("Use local OMP?") {
            self.choice(
                tr(
                    "Use the copy already on this computer?",
                    "이 컴퓨터에 있는 OMP를 사용할까요?",
                ),
                tr(
                    "OMP connects your AI account to Discord.",
                    "OMP는 AI 계정을 Discord와 연결해 주는 프로그램이에요.",
                ),
                Some(0),
            )
        } else {
            self.choice(
                tr("Download OMP for chat?", "채팅에 필요한 OMP를 받을까요?"),
                tr("Chat needs a compatible OMP. We can download a verified copy (331 MB) without replacing your programs.", "채팅하려면 호환되는 OMP가 필요해요. 기존 프로그램은 그대로 두고 안전성을 확인한 OMP(331 MB)를 받을 수 있어요."),
                Some(0),
            )
        }
    }

    fn account_prompt(&mut self, text: &str) -> win::AnyResult<()> {
        self.menu = chat_menu(text, &self.models, *KOREAN);
        let hint = if text.starts_with("Chat accounts: ") {
            tr(
                "Sign in to ChatGPT, Claude or both. Select a connected account to choose\na model. OMP keeps your sign-ins. API accounts can cost extra.",
                "ChatGPT와 Claude 모두 로그인할 수 있어요. 연결된 계정을 눌러 모델을 고르세요.\n로그인 정보는 OMP에 남고 API 계정은 별도 요금이 발생할 수 있어요.",
            )
        } else if self.models.is_empty()
            && self.menu.first().is_some_and(|(_, reply)| reply == "login")
        {
            tr(
                "No connected models found. Sign in to ChatGPT or set up just the panel.\nYou can connect an AI later.",
                "OMP에 연결된 모델을 찾지 못했어요. ChatGPT에 로그인하거나\n상황판만 연결하고 나중에 채팅을 설정할 수 있어요.",
            )
        } else {
            tr(
                "Use an existing OMP connection without copying your sign-in.\nCataly saves only the model name. API usage can cost extra.",
                "OMP에 연결된 구독을 그대로 쓸 수 있어요. 로그인 정보는 OMP에 남아요.\nCataly는 모델 이름만 저장해요. API는 별도 요금이 나올 수 있어요.",
            )
        };
        let select = self
            .menu
            .first()
            .and_then(|(_, value)| matches!(value.as_str(), "default" | "keep").then_some(0));
        self.choice(
            tr("Which AI should reply?", "어떤 AI로 대화할까요?"),
            hint,
            select,
        )
    }

    fn model_prompt(&mut self, text: &str) -> win::AnyResult<()> {
        let select = (self.models.len() == 1).then_some(0);
        self.menu = self
            .models
            .drain(..)
            .map(|model| {
                let title = model.split_once('/').map_or_else(
                    || model.clone(),
                    |(provider, name)| format!("{name}\n{provider}"),
                );
                (title, model)
            })
            .collect();
        if text.contains("N/P:") {
            self.menu.extend(options(&[
                ("Next page", "다음 페이지", "n"),
                ("Previous page", "이전 페이지", "p"),
            ]));
        }
        self.choice(
            tr(
                "Which model would you like to use?",
                "어떤 모델을 사용할까요?",
            ),
            tr(
                "Choose the AI that will reply in Discord. Only models listed by OMP are shown.",
                "Discord에서 대답할 AI를 골라 주세요. OMP에서 찾은 모델만 보여 드려요.",
            ),
            select,
        )
    }

    fn voice_prompt(&mut self, join: bool) -> win::AnyResult<()> {
        if join {
            self.menu = options(&[
                (
                    "Keep current setting (manual if new)",
                    "그대로 두기 (처음이면 수동)",
                    "",
                ),
                (
                    "Automatically join me for conversation",
                    "자동으로 통화 시작",
                    "on",
                ),
                (
                    "Manual only: /voice start",
                    "직접 시작: /voice start",
                    "off",
                ),
            ]);
            self.choice(
                tr(
                    "Join when you are alone?",
                    "혼자 있을 때 자동으로 통화할까요?",
                ),
                tr(
                    "Calls use your Codex subscription quota.",
                    "통화하면 Codex 구독 사용량을 써요.",
                ),
                Some(0),
            )
        } else {
            self.menu = options(&[
                (
                    "Keep current setting (off if new)",
                    "그대로 두기 (처음이면 음성 끄기)",
                    "",
                ),
                ("Codex subscription", "Codex 구독", "Codex"),
                ("OpenAI API", "OpenAI API", "OpenAI"),
                ("Gemini API", "Gemini API", "Gemini"),
                ("Off", "음성 끄기", "Off"),
            ]);
            self.choice(
                tr("Would you like voice calls?", "음성 통화도 사용할까요?"),
                tr("Voice is optional. Keep your current setting if you’re not sure.\nCodex needs a separate sign-in. API calls are billed separately.", "음성 통화는 선택 사항이에요. 처음에 글로만 대화하려면 그대로 두세요.\nCodex는 별도 로그인이 필요해요. API 통화는 별도 요금이 나와요."),
                Some(0),
            )
        }
    }

    fn start_prompt(&mut self, text: &str) -> win::AnyResult<()> {
        self.append_log(text);
        self.menu = options(&[
            ("Start chat now", "지금 채팅 시작", "start"),
            ("Leave chat off", "채팅을 켜지 않기", "skip"),
        ]);
        self.choice(
            tr("Start chat now?", "지금 채팅을 시작할까요?"),
            tr("Chat is off. Starting it can process waiting messages and use your account.", "채팅이 꺼져 있어요. 지금 시작하면 기다리던 메시지에 답하면서\n선택한 계정의 사용량을 쓸 수 있어요."),
            None,
        )
    }

    fn guided_field(
        &mut self,
        secret: bool,
        text: &str,
        heading: &str,
        hint: &str,
    ) -> win::AnyResult<()> {
        if !secret || text.contains("voice API key") {
            self.guide = None;
        }
        let stage = if secret {
            Stage::SecretPrompt
        } else {
            Stage::PlainPrompt
        };
        self.screen(stage)?;
        surface::set(&self.heading, heading)?;
        surface::set(&self.status, hint)?;
        self.show_field(text.starts_with("Which one is yours?"))
    }

    fn prompt(&mut self, secret: bool, text: &str) -> win::AnyResult<()> {
        let text = visible(text);
        if let Some((heading, hint)) = crate::guide::field(&text, secret, *KOREAN) {
            return self.guided_field(secret, &text, heading, hint);
        }
        match (secret, text.as_str()) {
            (false, text)
                if text.starts_with("Install OMP?")
                    || text.starts_with("Repair OMP?")
                    || text.starts_with("Use local OMP?") =>
            {
                self.omp_prompt(text)
            }
            (true, "Claude sign-in code:") => {
                self.claude_pending = true;
                self.guide = None;
                self.screen(Stage::ClaudeCode)?;
                self.show_field(false)
            }
            (false, text)
                if text.starts_with("Chat accounts: ")
                    || text.starts_with("OMP chat:")
                    || text.starts_with("Current chat:") =>
            {
                self.account_prompt(text)
            }
            (false, text) if text.starts_with("Chat model:") && !self.models.is_empty() => {
                self.model_prompt(text)
            }
            (false, text) if text.starts_with("Start chat?") => self.start_prompt(text),
            (false, text)
                if text.starts_with("Chat sign-in:") || text.starts_with("Other chat models:") =>
            {
                self.menu = options(&[
                    ("Sign in with ChatGPT", "ChatGPT 로그인", "login"),
                    ("Continue without signing in", "로그인 없이 계속", "skip"),
                ]);
                self.choice(
                    tr("Sign in to ChatGPT?", "ChatGPT에 로그인할까요?"),
                    tr(
                        "Your browser will open if you choose to sign in.",
                        "로그인을 선택하면 웹 브라우저가 열려요.",
                    ),
                    Some(usize::from(text.starts_with("Other chat models:"))),
                )
            }
            (false, text) if text.starts_with("Codex sign-in:") => {
                self.guide = None;
                self.display_prompt(Stage::Acknowledge,
                    tr("Sign in for voice calls", "음성 통화용 로그인"),
                    tr("Sign in to ChatGPT in your browser. Voice uses a separate sign-in from OMP chat.", "브라우저에서 ChatGPT에 로그인하세요. 음성 통화는 OMP 채팅과 별도로 로그인해요."))?;
                self.action
                    .hwnd()
                    .SetWindowText(tr("&Sign in with ChatGPT", "ChatGPT 로그인"))?;
                Ok(())
            }
            (false, text) if text.starts_with("Codex CLI required:") => {
                self.guide = None;
                self.screen(Stage::CodexRequired)?;
                self.action.hwnd().SetFocus();
                Ok(())
            }
            (false, text) if text.starts_with("Discord voice:") => self.voice_prompt(false),
            (false, text) if text.starts_with("Codex auto-join:") => self.voice_prompt(true),
            (false, "Apply these changes? [Y/n]") => {
                self.guide = None;
                self.screen(Stage::Apply)?;
                self.action.hwnd().SetFocus();
                Ok(())
            }
            (
                false,
                "Press Enter once it is on:"
                | "Select Continue after saving the change in Discord.",
            ) => {
                self.guide = Some(Guide::Portal);
                self.display_prompt(Stage::Acknowledge,
                    tr("Let the bot read your messages", "봇이 메시지를 읽도록 허용해 주세요"),
                    tr("Under Bot → Privileged Gateway Intents, enable Message Content Intent.\nClick Save Changes in Discord, then Continue here.", "Bot → Privileged Gateway Intents에서 Message Content Intent를 켜세요.\nDiscord에서 Save Changes를 누른 뒤 이곳에서 ‘다음’을 누르세요."))
            }
            (secret, question) => {
                let stage = if secret {
                    Stage::SecretPrompt
                } else {
                    Stage::PlainPrompt
                };
                self.screen(stage)?;
                surface::set(
                    &self.heading,
                    tr("One more detail", "한 가지 더 확인할게요"),
                )?;
                surface::set(&self.status, question)?;
                self.show_field(!self.log.is_empty())
            }
        }
    }

    fn display_prompt(&mut self, stage: Stage, heading: &str, hint: &str) -> win::AnyResult<()> {
        self.screen(stage)?;
        surface::set(&self.heading, heading)?;
        surface::set(&self.status, hint)?;
        self.action.hwnd().SetFocus();
        Ok(())
    }

    fn show_field(&self, needs_log: bool) -> win::AnyResult<()> {
        let secret = matches!(self.stage, Stage::SecretPrompt | Stage::ClaudeCode);
        let token = secret && matches!(self.guide, Some(Guide::Portal)) && !needs_log;
        let edit = if secret { &self.secret } else { &self.plain };
        edit.limit_text(Some(if self.stage == Stage::ClaudeCode {
            4096
        } else {
            1024
        }));
        let (name, y) = if self.stage == Stage::ClaudeCode {
            (
                tr(
                    "Optional · Redirect URL or code (hidden)",
                    "선택 · 마지막 주소 또는 인증 코드 (비공개)",
                ),
                210,
            )
        } else if token {
            (
                tr(
                    "Bot token  ·  Hidden as you type",
                    "봇 토큰 붙여넣기  ·  입력한 내용은 가려져요",
                ),
                310,
            )
        } else {
            let name = if secret {
                tr(
                    "Secret key  ·  Hidden as you type",
                    "비밀 키  ·  입력한 내용은 가려져요",
                )
            } else {
                tr("Your answer", "입력란")
            };
            (name, if needs_log { 395 } else { 190 })
        };
        show(self.activity.hwnd(), needs_log);
        show(self.token_steps.hwnd(), token);
        surface::set(&self.field_name, name)?;
        edit.set_text("")?;
        for (hwnd, top) in [(self.field_name.hwnd(), y), (edit.hwnd(), y + 31)] {
            hwnd.SetWindowPos(
                win::HwndPlace::None,
                point(LEFT, top).into(),
                win::SIZE::default(),
                co::SWP::NOSIZE | co::SWP::NOZORDER | co::SWP::NOACTIVATE,
            )?;
            show(hwnd, true);
        }
        if token
            && self
                .log
                .lines()
                .next_back()
                .is_some_and(|s| s.starts_with("Discord refused that token"))
        {
            surface::set(
                &self.caption,
                tr(
                    "Invalid token. Copy it again.",
                    "토큰을 다시 복사해 주세요.",
                ),
            )?;
            show(self.caption.hwnd(), true);
        }
        edit.hwnd().SetFocus();
        Ok(())
    }

    fn append_log(&mut self, text: &str) {
        for line in text.split('\n') {
            self.log.push_str(&visible(line));
            self.log.push_str("\r\n");
        }
        if self.log.len() > LOG_LIMIT {
            let cut = self.log.ceil_char_boundary(self.log.len() - LOG_LIMIT);
            self.log.drain(..cut);
        }
    }

    fn redraw_log(&self) -> win::AnyResult<()> {
        if self.stage == Stage::Connecting {
            show(self.activity.hwnd(), !self.log.is_empty());
        }
        self.activity.set_text(&self.log)?;
        self.activity.set_selection(i32::MAX, i32::MAX);
        Ok(())
    }

    fn complete_connect(&mut self, result: Result<(), String>) -> win::AnyResult<()> {
        self.session = None;
        self.claude_pending = false;
        self.plain.set_text("")?;
        self.secret.set_text("")?;
        let stage = if let Some(fault) = self.fault.take() {
            self.append_log(fault);
            Stage::ConnectFailed
        } else if let Some(Completion::Unconfirmed(reason)) = &self.completion {
            let reason = reason.clone();
            self.append_log(&reason);
            Stage::Unconfirmed
        } else {
            match result {
                Ok(()) if matches!(self.completion, Some(Completion::Panel(_))) => Stage::Finish,
                Ok(()) => {
                    self.append_log("Cataly stopped without confirming the Discord panel. Retry setup to confirm it.");
                    Stage::ConnectFailed
                }
                Err(error) => {
                    self.append_log(&error);
                    Stage::ConnectFailed
                }
            }
        };
        if stage == Stage::Finish {
            self.log.clear();
            let notice = std::mem::take(&mut self.notice);
            self.append_log(&notice);
            self.notice = notice;
        }
        self.redraw_log()?;
        self.screen(stage)?;
        self.action.hwnd().SetFocus();
        Ok(())
    }

    fn end_session(&mut self, result: Result<(), String>) -> win::AnyResult<bool> {
        if matches!(&result, Err(error) if error == TIMEOUT) {
            return self.timed_out();
        }
        match self.stage {
            Stage::Stopping => {
                self.session = None;
                return Ok(true);
            }
            Stage::Checking { .. } => self.checked(result.is_ok() && self.fault.is_none())?,
            Stage::Removing => self.finish_removal(result)?,
            _ => self.complete_connect(result)?,
        }
        Ok(false)
    }

    fn timed_out(&mut self) -> win::AnyResult<bool> {
        self.session = None;
        self.installer = None;
        self.monitor.updates = None;
        self.guide = None;
        self.installed = Some(Err(TIMEOUT.into()));
        self.screen(Stage::TimedOut)?;
        self.close.hwnd().SetFocus();
        Ok(false)
    }

    fn tick(&mut self) -> win::AnyResult<bool> {
        // Release the running Start menu image so the retirement helper can finish.
        if self.stage == Stage::Removed && self.monitor.since.elapsed() >= Duration::from_secs(3) {
            return Ok(true);
        }
        if let Some(updates) = &self.monitor.updates {
            let latest = updates.try_iter().last();
            if let Some(value) = latest {
                self.milestone(value)?;
            }
        }
        self.refresh_time()?;
        if let Some(installer) = &self.installer {
            match installer.try_recv() {
                Ok(result) => {
                    self.installer = None;
                    return self.complete_install(result);
                }
                Err(TryRecvError::Disconnected) => return self.timed_out(),
                Err(TryRecvError::Empty) => {}
            }
        }
        if self
            .stage
            .limit()
            .is_some_and(|limit| self.monitor.since.elapsed() >= limit)
        {
            return self.timed_out();
        }
        self.drain_session()
    }

    fn drain_session(&mut self) -> win::AnyResult<bool> {
        let mut changed = false;
        for _ in 0..64 {
            let Some(session) = &self.session else { break };
            let connecting = self.stage == Stage::Connecting && self.completion.is_none();
            match session.receive() {
                Ok(Event::End(result)) => return self.end_session(result),
                Err(TryRecvError::Disconnected) => {
                    return self
                        .end_session(Err("Setup stopped unexpectedly. Please retry.".into()));
                }
                Err(TryRecvError::Empty) => break,
                // While stopping, drain the channel without displaying new prompts.
                _ if self.stage == Stage::Stopping => {}
                Ok(Event::Progress(value)) => self.milestone(value)?,
                Ok(event) if matches!(self.stage, Stage::Checking { .. }) => {
                    self.record_check(event);
                }
                Ok(Event::Log(text)) => {
                    self.monitor.activity();
                    self.append_log(&text);
                    changed = true;
                }
                Ok(_) if self.fault.is_some() => {}
                Ok(Event::Home(url)) if connecting => {
                    self.home = Some(url);
                }
                Ok(Event::Model(model)) if connecting => {
                    self.models.push(model);
                }
                Ok(Event::Prompt {
                    secret: false,
                    text,
                }) if self.claude_pending
                    && text == "Claude sign-in complete."
                    && matches!(self.stage, Stage::ClaudeCode | Stage::Connecting) =>
                {
                    // A callback and a pasted code can arrive together. Clear the field
                    // and acknowledge the login before accepting any model input.
                    self.claude_pending = false;
                    self.secret.set_text("")?;
                    self.send_answer("continue".into())?;
                }
                Ok(Event::Prompt { secret, text }) if connecting => {
                    self.prompt(secret, &text)?;
                    changed = true;
                }
                Ok(Event::Guide(guide)) => {
                    if matches!(guide, Guide::Invite(_)) {
                        surface::set(
                            &self.status,
                            tr(
                                "Click Invite bot, choose your Discord server and select Authorize. Setup continues automatically.",
                                "‘내 서버에 봇 초대’를 눌러 서버를 고르고 승인하세요. 연결되면 자동으로 넘어가요.",
                            ),
                        )?;
                    }
                    self.guide = Some(guide);
                    self.update_link()?;
                }
                Ok(Event::Notice(notice)) if connecting => {
                    self.append_log(&notice);
                    if self.notice.len() < LOG_LIMIT {
                        if !self.notice.is_empty() {
                            self.notice.push('\n');
                        }
                        self.notice.push_str(&notice);
                    }
                    changed = true;
                }
                Ok(Event::Completion(completion)) if connecting => {
                    self.completion = Some(completion);
                }
                Ok(Event::Fault(fault)) => {
                    self.stop_for_fault(fault)?;
                }
                Ok(
                    Event::Model(_)
                    | Event::Home(_)
                    | Event::Report(_)
                    | Event::Fresh { .. }
                    | Event::Installed(_)
                    | Event::Prompt { .. }
                    | Event::Notice(_)
                    | Event::Completion(_),
                ) => {
                    self.stop_for_fault(
                        "Cataly sent setup steps out of order. Close Setup and try the installer again.",
                    )?;
                }
            }
        }
        if changed {
            self.redraw_log()?;
        }
        Ok(false)
    }

    fn stop_for_fault(&mut self, fault: &'static str) -> win::AnyResult<()> {
        self.fault = Some(fault);
        if let Some(session) = &self.session {
            session.stop();
        }
        self.plain.set_text("")?;
        self.secret.set_text("")?;
        self.screen(Stage::Connecting)
    }

    fn request_close(&mut self) -> win::AnyResult<bool> {
        if matches!(
            self.stage,
            Stage::Installing | Stage::Checking { recover: true } | Stage::Removing
        ) || self.stage == Stage::Stopping && self.session.is_some()
        {
            return Ok(false);
        }
        if let Some(session) = &self.session {
            session.stop();
            self.secret.set_text("")?;
            self.plain.set_text("")?;
            self.screen(Stage::Stopping)?;
            return Ok(false);
        }
        Ok(true)
    }
}

fn visible(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || *c == '\t')
        .collect()
}

fn show(control: &win::HWND, visible: bool) {
    control.ShowWindow(if visible {
        co::SW::SHOWNA
    } else {
        co::SW::HIDE
    });
}

fn button(
    window: &gui::WindowMain,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    primary: bool,
) -> gui::Button {
    let control = gui::Button::new(
        window,
        gui::ButtonOpts {
            position: point(x, y),
            width: px(width),
            height: px(height),
            window_style: HIDDEN | co::WS::TABSTOP | co::WS::GROUP,
            control_style: if primary {
                co::BS::DEFPUSHBUTTON
            } else {
                co::BS::PUSHBUTTON
            },
            // IsDialogMessage routes Enter from a single-line edit to IDOK.
            ctrl_id: if primary { co::DLGID::OK.raw() } else { 0 },
            ..Default::default()
        },
    );
    surface::style_button(&control, primary);
    control
}

fn edit(window: &gui::WindowMain, control_style: co::ES) -> gui::Edit {
    gui::Edit::new(
        window,
        gui::EditOpts {
            position: point(LEFT, 341),
            width: px(CONTENT),
            height: px(31),
            control_style,
            window_style: HIDDEN | co::WS::TABSTOP,
            ..Default::default()
        },
    )
}

fn open_link(window: &gui::WindowMain, url: &str) {
    let opened = win::CoInitializeEx(co::COINIT::APARTMENTTHREADED | co::COINIT::DISABLE_OLE1DDE)
        .map_err(|err| err.to_string())
        .and_then(|_apartment| {
            window
                .hwnd()
                .ShellExecute("open", url, None, None, co::SW::SHOWNORMAL)
                .map_err(|err| err.to_string())
        });
    if let Err(err) = opened {
        let _ = window.hwnd().MessageBox(
            &format!("Could not open your web browser: {err}\n\nCopy this address into your browser:\n{url}"),
            TITLE,
            co::MB::ICONWARNING,
        );
    }
}

fn bind_choices(wizard: &Rc<RefCell<Wizard>>) {
    let controls = wizard.borrow();
    controls.secret.on().en_change({
        let caption = controls.caption.clone();
        move || {
            show(caption.hwnd(), false);
            Ok(())
        }
    });
    controls.choices.on().bn_clicked({
        let action = controls.action.clone();
        let choices = controls.choices.clone();
        move || {
            action
                .hwnd()
                .EnableWindow(choices.selected_index().is_some());
            Ok(())
        }
    });
    for (direction, button) in [&controls.previous, &controls.more].into_iter().enumerate() {
        let wizard = wizard.clone();
        button.on().bn_clicked(move || {
            let mut wizard = wizard.borrow_mut();
            if wizard.stage == Stage::Choice {
                if direction == 0 {
                    wizard.page = wizard.page.saturating_sub(1);
                } else if page_range(wizard.menu.len(), wizard.page).end < wizard.menu.len() {
                    wizard.page += 1;
                }
                wizard.show_page(None)?;
            }
            Ok(())
        });
    }
}

fn confirm_close(window: &gui::WindowMain, wizard: &RefCell<Wizard>) -> win::AnyResult<bool> {
    // MessageBox runs a nested event loop; drop the borrow before it pumps WM_TIMER.
    let ask = {
        let state = wizard.borrow();
        state.session.is_some()
            && !matches!(
                state.stage,
                Stage::Stopping | Stage::Checking { .. } | Stage::Removing
            )
    };
    Ok(!ask
        || window.hwnd().MessageBox(
            tr(
                "Stop setup? Changes already saved will be kept.",
                "설정을 중단할까요? 이미 저장한 내용은 유지돼요.",
            ),
            TITLE,
            co::MB::YESNO | co::MB::DEFBUTTON2 | co::MB::ICONQUESTION,
        )? == co::DLGID::YES)
}

fn confirm_recovery(window: &gui::WindowMain) -> win::SysResult<bool> {
    Ok(window.hwnd().MessageBox(
        tr("Restore the missing bridge, apply saved settings and start Cataly and chat as needed? Waiting messages may use your account.", "필요한 연결 파일을 복원하고 저장된 설정으로 Cataly와 채팅을 다시 시작할까요? 대기 메시지에 답하면서 계정 사용량을 쓸 수 있어요."),
        TITLE, co::MB::YESNO | co::MB::DEFBUTTON2 | co::MB::ICONQUESTION,
    )? == co::DLGID::YES)
}

fn confirm_purge(window: &gui::WindowMain) -> win::SysResult<bool> {
    Ok(window.hwnd().MessageBox(
        tr(
            "Permanently delete your local Cataly settings, bot tokens, conversations, files and backups? This cannot be undone. Shared OMP accounts are not removed.",
            "이 PC의 Cataly 설정, 봇 토큰, 대화, 파일과 백업을 영구 삭제할까요? 되돌릴 수 없어요. 공유 OMP 계정은 삭제하지 않아요.",
        ),
        TITLE,
        co::MB::YESNO | co::MB::DEFBUTTON2 | co::MB::ICONWARNING,
    )? == co::DLGID::YES)
}

fn bind_maintenance(wizard: &Rc<RefCell<Wizard>>, window: &gui::WindowMain) {
    wizard.borrow().update.on().bn_clicked({
        let wizard = wizard.clone();
        let window = window.clone();
        move || {
            let purge = {
                let state = wizard.borrow();
                state.stage == Stage::ConfirmRemoval && state.monitor.purge.is_checked()
            };
            // The modal dialog pumps window messages. Never hold a RefCell borrow across it.
            if purge && !confirm_purge(&window)? {
                return Ok(());
            }
            let mut wizard = wizard.borrow_mut();
            match wizard.stage {
                Stage::CodexRequired => wizard.send_answer("skip".into())?,
                Stage::ConfirmRemoval => wizard.remove(purge)?,
                Stage::InstallFailed => wizard.check(false)?,
                stage if stage.can_connect() || matches!(stage, Stage::Report(_)) => {
                    wizard.offer_install(Package::Latest)?;
                }
                _ => {}
            }
            Ok(())
        }
    });
}

fn setup_window() -> gui::WindowMain {
    gui::WindowMain::new(gui::WindowMainOpts {
        title: TITLE,
        size: point(WIDTH, HEIGHT),
        class_icon: gui::Icon::Id(101),
        class_bg_brush: gui::Brush::Color(co::COLOR::WINDOW),
        ..Default::default()
    })
}

fn bind_primary(wizard: &Rc<RefCell<Wizard>>, window: &gui::WindowMain) {
    wizard.borrow().action.on().bn_clicked({
        let wizard = wizard.clone();
        let window = window.clone();
        move || {
            let home = {
                let state = wizard.borrow();
                match state.stage {
                    Stage::Finish | Stage::Report(Report::Ready) => state.home.clone(),
                    _ => None,
                }
            };
            if let Some(url) = home {
                open_link(&window, &url);
                return Ok(());
            }
            let recover =
                matches!(wizard.borrow().stage, Stage::Report(r) if r.action() == Action::Recover);
            if recover && !confirm_recovery(&window)? {
                return Ok(());
            }
            if wizard.borrow_mut().action()? {
                window.close();
            }
            Ok(())
        }
    });
}

pub(super) fn run(uninstall_requested: bool) -> win::AnyResult<Option<Installation>> {
    let window = setup_window();
    let wizard = Wizard::new(&window, uninstall_requested);
    let (close, link) = (wizard.close.clone(), wizard.link.clone());
    let wizard = Rc::new(RefCell::new(wizard));
    bind_choices(&wizard);
    bind_primary(&wizard, &window);
    bind_maintenance(&wizard, &window);
    wizard.borrow().monitor.bind(&wizard);
    close.on().bn_clicked({
        let window = window.clone();
        move || {
            window.close();
            Ok(())
        }
    });
    link.on().bn_clicked({
        let wizard = wizard.clone();
        let window = window.clone();
        move || {
            let url = wizard.borrow().link_url().map(str::to_owned);
            if let Some(url) = url {
                open_link(&window, &url);
            }
            Ok(())
        }
    });
    window.on().wm_create({
        let wizard = wizard.clone();
        let window = window.clone();
        move |_| {
            wizard.borrow_mut().initialize()?;
            window.hwnd().SetTimer(TIMER, 100, None)?;
            Ok(0)
        }
    });
    window.on().wm_timer(TIMER, {
        let wizard = wizard.clone();
        let window = window.clone();
        move || {
            if wizard.borrow_mut().tick()? {
                window.close();
            }
            Ok(())
        }
    });
    window.on().wm(co::WM::CLOSE, {
        let wizard = wizard.clone();
        let window = window.clone();
        move |_| {
            if confirm_close(&window, &wizard)? && wizard.borrow_mut().request_close()? {
                window.hwnd().DestroyWindow()?;
            }
            Ok(0)
        }
    });
    let result = window.run_main(None);
    let mut wizard = wizard.borrow_mut();
    if let Some(installer) = wizard.installer.take() {
        // Respect the original deadline even if the window fails late in activation.
        let remaining = INSTALL_LIMIT.saturating_sub(wizard.monitor.since.elapsed());
        let _ = installer.recv_timeout(remaining);
    }
    if let Some(session) = wizard.session.take() {
        session.stop_and_wait();
    }
    result?;
    Ok(wizard.installed.take())
}
