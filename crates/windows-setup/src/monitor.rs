//! The setup timer paints observations only; no disk, network or child waits on this thread.
use std::sync::mpsc::Receiver;
use std::time::Instant;

use super::super::onboarding::{Diagnosis, Receipt};
use super::{
    ARGUMENTS, CONTENT, FIXTURE, HIDDEN, KOREAN, LEFT, Label, Mode, Package, Session, Stage,
    Wizard, button, co, gui, label, newer_setup, point, show, surface, tr, win,
};
use crate::status::{Action, Progress, Report};
use winsafe::prelude::*;

pub(super) struct Monitor {
    pub(super) prepare: gui::CheckBox,
    pub(super) purge: gui::CheckBox,
    again: gui::Button,
    configure: gui::Button,
    repair: gui::Button,
    remove: gui::Button,
    headline: gui::Label,
    explanation: gui::Label,
    footnote: gui::Label,
    pub(super) updates: Option<Receiver<Progress>>,
    pub(super) client: Option<Receipt>,
    report: Option<Diagnosis>,
    pub(super) fresh: Option<bool>,
    pub(super) prepared: bool,
    pub(super) completed: bool,
    stage: Option<Progress>,
    pub(super) since: Instant,
    last: Instant,
    seconds: Option<u64>,
}

fn show_uninstall(installed: bool, check: Option<Diagnosis>) -> bool {
    installed && check.is_some_and(|check| check.uninstall)
}

fn removal_stage(installed: bool, check: Option<Diagnosis>) -> Option<Stage> {
    if show_uninstall(installed, check) || check.is_some_and(|c| c.report == Report::Retiring) {
        Some(Stage::ConfirmRemoval)
    } else {
        installed.then_some(Stage::Install)
    }
}

impl Monitor {
    pub(super) fn new(window: &gui::WindowMain) -> Self {
        let now = Instant::now();
        Self {
            prepare: gui::CheckBox::new(
                window,
                gui::CheckBoxOpts {
                    text: tr(
                        "Check OMP first and install a verified copy if needed (331 MB)",
                        "채팅용 OMP를 먼저 확인하고 필요하면 설치하기 (331 MB)",
                    ),
                    position: point(LEFT, 441),
                    size: point(CONTENT, 32),
                    window_style: HIDDEN | co::WS::GROUP | co::WS::TABSTOP,
                    ..Default::default()
                },
            ),
            purge: gui::CheckBox::new(
                window,
                gui::CheckBoxOpts {
                    text: tr(
                        "Also delete my local Cataly data and Cataly’s private OMP download",
                        "Cataly의 로컬 데이터와 Cataly 전용 OMP도 삭제",
                    ),
                    position: point(LEFT, 355),
                    size: point(CONTENT, 36),
                    window_style: HIDDEN | co::WS::GROUP | co::WS::TABSTOP,
                    ..Default::default()
                },
            ),
            headline: label(window, Label::Heading, "", (LEFT, 214), (CONTENT, 44)),
            explanation: label(window, Label::Hint, "", (LEFT, 269), (CONTENT, 78)),
            footnote: label(window, Label::Caption, "", (LEFT, 405), (CONTENT, 32)),
            again: button(window, LEFT, 351, 141, 38, false),
            configure: button(window, 183, 351, 171, 38, false),
            repair: button(window, 364, 351, 155, 38, false),
            remove: button(window, 529, 351, 119, 38, false),
            updates: None,
            client: None,
            report: None,
            fresh: None,
            prepared: false,
            completed: false,
            stage: None,
            since: now,
            last: now,
            seconds: None,
        }
    }

    pub(super) fn removal(&self) -> Option<Stage> {
        removal_stage(self.client.is_some(), self.report)
    }

    pub(super) fn activity(&mut self) {
        self.last = Instant::now();
    }

    pub(super) fn reset(&mut self) {
        self.since = Instant::now();
        self.last = self.since;
        self.seconds = None;
        self.stage = None;
        for hwnd in [
            self.prepare.hwnd(),
            self.purge.hwnd(),
            self.headline.hwnd(),
            self.explanation.hwnd(),
            self.footnote.hwnd(),
            self.again.hwnd(),
            self.configure.hwnd(),
            self.repair.hwnd(),
            self.remove.hwnd(),
        ] {
            show(hwnd, false);
        }
    }

    fn info(&self, heading: &str, explanation: &str) -> win::SysResult<()> {
        surface::set(&self.headline, heading)?;
        surface::set(&self.explanation, explanation)?;
        show(self.headline.hwnd(), true);
        show(self.explanation.hwnd(), true);
        Ok(())
    }

    fn removal_options(&self) -> win::SysResult<()> {
        self.purge.set_check(false);
        if self.client.is_none() {
            return self.info(
                tr("Finish removing program files", "프로그램 파일 제거 마무리"),
                tr(
                    "Only the pending removal will be completed. No new installation or local data will be removed.",
                    "진행 중인 제거만 마무리해요. 새 설치나 로컬 데이터는 삭제하지 않아요.",
                ),
            );
        }
        show(self.purge.hwnd(), true);
        self.info(
            tr("Keep data for reinstall?", "재설치에 쓸 데이터를 남길까요?"),
            tr(
                "By default we keep your settings, bot tokens, conversations and backups.\nChoose below to delete them permanently. Shared OMP sign-ins stay.",
                "기본적으로 설정, 봇 토큰, 대화, 백업을 남겨요. 아래 항목을 선택하면\n이 데이터를 영구 삭제해요. 다른 앱과 공유하는 OMP 로그인은 유지돼요.",
            ),
        )
    }

    fn note(&self, value: &str) -> win::SysResult<()> {
        surface::set(&self.footnote, value)?;
        show(self.footnote.hwnd(), true);
        Ok(())
    }

    pub(super) fn bind(&self, wizard: &super::Rc<super::RefCell<Wizard>>) {
        self.again.on().bn_clicked({
            let wizard = wizard.clone();
            move || {
                let mut wizard = wizard.borrow_mut();
                if matches!(wizard.stage, Stage::Report(_)) {
                    wizard.check(false)?;
                }
                Ok(())
            }
        });
        self.configure.on().bn_clicked({
            let wizard = wizard.clone();
            move || wizard.borrow_mut().offer_connection()
        });
        self.repair.on().bn_clicked({
            let wizard = wizard.clone();
            move || wizard.borrow_mut().offer_install(Package::Repair)
        });
        self.remove.on().bn_clicked({
            let wizard = wizard.clone();
            move || wizard.borrow_mut().offer_removal()
        });
    }
}

#[test]
fn management_keeps_legacy_diagnostics_without_offering_uninstall() {
    // Both 0.2.32 and 0.3.0 diagnose normally, even after a rollback.
    for (token, report) in [("ready", Report::Ready), ("setup", Report::Setup)] {
        let old = Diagnosis::parse(token);
        assert_eq!(old.map(|check| check.report), Some(report));
        assert!(!show_uninstall(true, old));
        let current = Diagnosis::parse(&format!("{token} uninstall"));
        assert!(show_uninstall(true, current));
        assert!(!show_uninstall(false, current));
    }
    assert!(!show_uninstall(
        true,
        Diagnosis::parse("ready uninstall extra")
    ));
}

#[test]
fn direct_uninstall_offers_update_before_removal_on_old_clients() {
    let old = Diagnosis::parse("ready");
    assert!(removal_stage(true, old) == Some(Stage::Install));
    assert!(removal_stage(true, None) == Some(Stage::Install));
    assert!(removal_stage(false, None).is_none());
    let current = Diagnosis::parse("ready uninstall");
    assert!(removal_stage(true, current) == Some(Stage::ConfirmRemoval));
    let pending = Some(Diagnosis {
        report: Report::Retiring,
        uninstall: false,
    });
    assert!(removal_stage(false, pending) == Some(Stage::ConfirmRemoval));
}

impl Wizard {
    pub(super) fn record_check(&mut self, event: super::Event) {
        use super::Event;
        match event {
            Event::Fresh {
                omp_found,
                retained,
            } => {
                self.monitor.fresh = Some(omp_found);
                self.package = if retained {
                    Package::Latest
                } else {
                    Package::Tagged
                };
            }
            Event::Installed(client) => self.monitor.client = Some(client),
            Event::Home(url) => self.home = Some(url),
            Event::Report(report) if self.monitor.report.is_none() => {
                self.monitor.report = Some(report);
            }
            Event::Log(_) => {}
            _ => {
                self.fault = Some("Unexpected response from the health check.");
                if let Some(session) = &self.session {
                    session.stop();
                }
            }
        }
    }
    pub(super) fn check(&mut self, recover: bool) -> win::AnyResult<()> {
        self.monitor.report = None;
        self.monitor.fresh = None;
        self.home = None;
        self.monitor.client = None;
        self.guide = None;
        self.completion = None;
        self.fault = None;
        self.log.clear();
        self.screen(Stage::Checking { recover })?;
        self.heading.hwnd().GetParent()?.SetFocus();
        match Session::start(if recover {
            Mode::Recover
        } else {
            Mode::Diagnose
        }) {
            Ok(session) => self.session = Some(session),
            Err(_) => self.screen(Stage::Report(Report::Failed))?,
        }
        Ok(())
    }

    pub(super) fn checked(&mut self, success: bool) -> win::AnyResult<()> {
        self.session = None;
        if !success {
            self.monitor.report = None;
        }
        if std::mem::take(&mut self.uninstall_requested) {
            if self.monitor.client.is_some() {
                return self.offer_removal();
            }
            if self.monitor.fresh.is_some() {
                self.screen(Stage::Absent)?;
                self.close.hwnd().SetFocus();
                return Ok(());
            }
        }
        let state = &self.monitor;
        let result = if !success {
            if state.client.is_none() {
                Report::Damaged
            } else {
                Report::Failed
            }
        } else if state.fresh.is_some() && !state.completed {
            self.sign_in.set_check(true);
            self.monitor.prepare.set_check(true);
            self.screen(Stage::Install)?;
            self.action.hwnd().SetFocus();
            return Ok(());
        } else {
            state.report.map_or(Report::Failed, |check| check.report)
        };
        if self.monitor.client.is_some() {
            self.outcome.checked();
        }
        self.screen(Stage::Report(result))?;
        self.action.hwnd().SetFocus();
        Ok(())
    }

    pub(super) fn offer_install(&mut self, package: Package) -> win::AnyResult<()> {
        self.package = package;
        self.monitor.prepare.set_check(false);
        self.screen(Stage::Install)?;
        self.action.hwnd().SetFocus();
        Ok(())
    }

    pub(super) fn present_monitor(&self) -> win::AnyResult<()> {
        let m = &self.monitor;
        match self.stage {
            Stage::Install | Stage::InstallFailed if !FIXTURE => {
                show(m.prepare.hwnd(), true);
                if self.stage == Stage::InstallFailed
                    && self.log.starts_with("OMP preparation failed")
                {
                    surface::set(
                        &self.heading,
                        tr("OMP wasn’t ready", "OMP를 준비하지 못했어요"),
                    )?;
                    surface::set(
                        &self.status,
                        tr(
                            "Try again, or clear the OMP checkbox to install Cataly only.\nYou can add OMP when connecting Discord.",
                            "다시 시도하거나 아래 체크를 해제하고 Cataly만 설치하세요.\nDiscord를 연결할 때도 OMP를 준비할 수 있어요.",
                        ),
                    )?;
                } else if let Some(found) = m.fresh {
                    if self.package == Package::Latest && self.stage == Stage::Install {
                        surface::set(&self.heading, tr("Reinstall Cataly", "Cataly 다시 설치"))?;
                        surface::set(
                            &self.status,
                            tr(
                                "We found your saved settings. Install the latest release, then check\nwhat’s ready before restarting chat.",
                                "기존 설정을 찾았어요. 최신 버전을 설치한 뒤 연결 상태를 확인해요.\n저장된 설정과 대화는 지우지 않아요.",
                            ),
                        )?;
                        self.action
                            .hwnd()
                            .SetWindowText(tr("&Reinstall", "다시 설치"))?;
                    }
                    m.note(if found {
                        tr(
                            "OMP found on this PC. Setup can check its version.",
                            "이 PC에서 OMP를 찾았어요. 설치할 때 버전을 확인할 수 있어요.",
                        )
                    } else {
                        tr(
                            "No OMP found in the usual folders. Chat needs OMP.",
                            "기본 위치에서 OMP를 찾지 못했어요. 채팅하려면 OMP가 필요해요.",
                        )
                    })?;
                } else if self.stage == Stage::Install {
                    self.present_maintenance()?;
                }
            }
            Stage::Installing => {
                self.progress.set_position(0);
                m.info(
                    tr("Installation progress · 0%", "설치 진행률 · 0%"),
                    tr(
                        "Preparing the signed installer…",
                        "서명된 설치 파일을 준비하고 있어요.",
                    ),
                )?;
            }
            Stage::Connect if m.completed => {
                surface::set(
                    &self.heading,
                    tr(
                        "Files installed · Connect your account",
                        "파일 설치 완료 · 계정 연결하기",
                    ),
                )?;
            }
            Stage::ConfirmRemoval => m.removal_options()?,
            Stage::Report(report) => self.present_report(report)?,
            _ => {}
        }
        Ok(())
    }

    fn present_maintenance(&self) -> win::AnyResult<()> {
        let (title, hint, action) = if self.package == Package::Repair {
            (
                tr("Repair installed files", "설치된 파일 복구"),
                tr(
                    "Download this version again and restore its verified files.\nYour conversations, settings and sign-ins stay on this PC.",
                    "같은 버전을 다시 받아 손상된 파일과 바로가기를 복구해요.\n기존 대화, 설정, 로그인 정보는 유지돼요.",
                ),
                tr("&Repair", "복구"),
            )
        } else {
            if self.monitor.removal() == Some(Stage::Install) {
                self.monitor.note(tr(
                    "Update Cataly first, then choose Uninstall. Nothing is removed now.",
                    "먼저 업데이트한 뒤 제거를 선택하세요. 지금은 아무것도 삭제하지 않아요.",
                ))?;
            }
            (
                tr("Install the latest stable release", "최신 정식 버전 설치"),
                tr(
                    "Download the latest release. If already up to date, repair it.\nA running hub may restart. Finish active work first.",
                    "최신 정식 버전을 받거나 같은 버전이면 설치를 복구해요.\nCataly가 다시 시작될 수 있으니 진행 중인 작업을 먼저 마치세요.",
                ),
                tr("&Install latest", "최신 버전 설치"),
            )
        };
        surface::set(&self.heading, title)?;
        surface::set(&self.status, hint)?;
        self.action.hwnd().SetWindowText(action)?;
        Ok(())
    }

    fn present_report(&self, report: Report) -> win::AnyResult<()> {
        let m = &self.monitor;
        let newer = m
            .client
            .as_ref()
            .is_some_and(|client| ARGUMENTS.is_some_and(|args| newer_setup(&client.version, args)));
        let open_chat = report == Report::Ready && self.home.is_some();
        let label = match report.action() {
            Action::Configure => tr("&Connect accounts", "계정 연결"),
            Action::Remove => tr("Finish &removal", "제거 마무리"),
            Action::Recover => tr("&Recover", "복구하고 시작"),
            Action::Install if newer => tr("&Update", "업데이트"),
            Action::Install => tr("&Repair install", "설치 복구"),
            Action::Recheck if open_chat => tr("&Open chat", "대화방 열기"),
            Action::Recheck => tr("&Check again", "다시 검사"),
        };
        let (title, hint) = report.message(*KOREAN);
        surface::set(&self.heading, title)?;
        surface::set(&self.status, hint)?;
        let (reason, next) = match report.action() {
            Action::Remove => (
                tr("Keep your settings", "기존 설정 유지"),
                tr(
                    "We’ll check which program files still need to be removed.\nThis will not delete any local data.",
                    "제거할 프로그램 파일을 확인해요.\n로컬 데이터는 삭제하지 않아요.",
                ),
            ),
            Action::Recover => (
                tr("What recovery does", "복구하기 전에 확인해 주세요"),
                tr(
                    "Restore the missing bridge, apply settings and resume chat as needed.\nWaiting messages may use your account. We’ll ask first.",
                    "필요한 연결 파일을 복원하고 설정을 적용한 뒤 채팅을 다시 시작해요.\n쌓인 메시지에 답하면서 계정 사용량을 쓸 수 있어요.",
                ),
            ),
            Action::Configure => (
                tr("Set up your connection", "계정과 Discord 연결"),
                tr(
                    "Use the saved OMP account or pick another model.\nSetup asks before saving any changes.",
                    "OMP에 연결한 계정을 쓰거나 다른 모델을 고를 수 있어요.\n저장하기 전에 선택한 설정을 확인할 수 있어요.",
                ),
            ),
            Action::Install => (
                tr("Keep your settings", "설정과 로그인은 유지돼요"),
                tr(
                    "Verify the signed release and repair the installation.\nDo not delete CatalyData.",
                    "서명이 확인된 파일로 설치를 복구할 수 있어요.\n설정과 로그인 정보가 든 CatalyData를 지우지 마세요.",
                ),
            ),
            Action::Recheck => (
                tr("Connection options", "연결 관리"),
                tr(
                    "Check again without changes. Use Connection setup to review Discord,\nAI or Windows sign-in startup.",
                    "다시 검사는 설정을 바꾸지 않아요. AI 계정, Discord 서버, Windows 로그인 시\n자동 실행은 ‘연결 설정’에서 확인하세요.",
                ),
            ),
        };
        m.info(reason, next)?;
        self.action.hwnd().SetWindowText(label)?;
        self.management_controls(report, newer, open_chat)
    }

    fn management_controls(
        &self,
        report: Report,
        newer: bool,
        open_chat: bool,
    ) -> win::AnyResult<()> {
        let m = &self.monitor;
        self.update.hwnd().SetWindowText(if newer {
            tr("&Update Cataly", "Cataly 업데이트")
        } else {
            tr("&Get latest version", "최신 버전 설치")
        })?;
        show(
            self.update.hwnd(),
            !matches!(report.action(), Action::Install | Action::Remove),
        );
        m.again
            .hwnd()
            .SetWindowText(tr("Check again", "다시 검사"))?;
        m.configure
            .hwnd()
            .SetWindowText(tr("Connection setup", "연결 설정"))?;
        m.repair
            .hwnd()
            .SetWindowText(tr("Repair files", "파일 복구"))?;
        m.remove.hwnd().SetWindowText(tr("Uninstall", "제거"))?;
        show(
            m.repair.hwnd(),
            m.client.is_some() && !newer && report.action() != Action::Install,
        );
        show(
            m.remove.hwnd(),
            show_uninstall(m.client.is_some(), m.report),
        );
        show(
            m.again.hwnd(),
            open_chat || report.action() != Action::Recheck,
        );
        show(
            m.configure.hwnd(),
            report.action() != Action::Configure && m.client.is_some(),
        );
        if let Some(client) = &m.client {
            let version = &client.version;
            let state = if m.removal() == Some(Stage::Install) {
                tr(
                    "Update first to uninstall",
                    "제거하려면 먼저 업데이트하세요",
                )
            } else if m.completed {
                tr("Install complete · 100%", "설치 완료 · 100%")
            } else {
                tr("Installed version", "설치된 버전")
            };
            m.note(&format!("{state}   ·   Cataly {version}"))?;
        }
        Ok(())
    }

    pub(super) fn milestone(&mut self, value: Progress) -> win::AnyResult<()> {
        let m = &mut self.monitor;
        if m.stage == Some(value) {
            return Ok(());
        }
        let caption = value.caption(*KOREAN);
        if self.stage == Stage::Installing {
            let Some(percent) = value.installation(m.prepared) else {
                return Ok(());
            };
            if m.stage
                .and_then(|p| p.installation(m.prepared))
                .is_some_and(|n| n > percent)
            {
                return Ok(());
            }
            self.progress.set_position(percent);
            let detail = if let Progress::Download(percent) = value {
                format!("{caption} · {percent}%  /  331 MB")
            } else {
                caption.to_owned()
            };
            m.info(
                &format!(
                    "{} · {percent}%",
                    tr("Installation progress", "설치 진행률")
                ),
                &detail,
            )?;
        } else if self.stage == Stage::Connecting {
            if let Progress::Download(n) = value {
                if !matches!(m.stage, Some(Progress::Download(_))) {
                    self.progress.set_marquee(false);
                }
                self.progress.set_position(n);
                surface::set(&self.heading, &format!("{caption} · {n}%"))?;
            } else {
                self.progress.set_marquee(true);
                surface::set(&self.heading, caption)?;
            }
        } else if matches!(self.stage, Stage::Checking { .. }) {
            surface::set(&self.status, caption)?;
        } else {
            return Ok(());
        }
        m.stage = Some(value);
        m.last = Instant::now();
        m.seconds = None;
        Ok(())
    }

    pub(super) fn refresh_time(&mut self) -> win::AnyResult<()> {
        if !matches!(
            self.stage,
            Stage::Installing
                | Stage::Checking { .. }
                | Stage::Connecting
                | Stage::Stopping
                | Stage::Removing
        ) {
            return Ok(());
        }
        let m = &mut self.monitor;
        let elapsed = m.since.elapsed().as_secs();
        if m.seconds == Some(elapsed) {
            return Ok(());
        }
        m.seconds = Some(elapsed);
        let idle = m.last.elapsed().as_secs();
        let mut line = format!(
            "{} {:02}:{:02}",
            tr("Elapsed", "경과 시간"),
            elapsed / 60,
            elapsed % 60
        );
        if idle >= 30 {
            use std::fmt::Write as _;
            if *KOREAN {
                write!(
                    line,
                    "   ·   {idle}초 동안 새 진행 정보 없음 · 연결 상태를 확인하세요"
                )?;
            } else {
                write!(
                    line,
                    "   ·   No progress update for {idle}s. Check your connection."
                )?;
            }
        }
        m.note(&line)?;
        Ok(())
    }
}
