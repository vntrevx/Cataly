//! Only typed milestones from the bootstrap and the installed CLI affect the UI.
//! A timer can report elapsed time but must never move the percentage.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Progress {
    Manifest,
    Signature,
    Binary,
    Bridge,
    OmpCheck,
    Download(u32),
    Verify,
    OmpReady,
    Activate,
    Finishing,
    Config,
    Hub,
    Chat,
    Repair,
}

impl Progress {
    pub(crate) fn parse(token: &str) -> Option<Self> {
        Some(match token {
            "manifest" => Self::Manifest,
            "signature" => Self::Signature,
            "binary" => Self::Binary,
            "bridge" => Self::Bridge,
            "omp-check" => Self::OmpCheck,
            "omp-verify" => Self::Verify,
            "omp-ready" => Self::OmpReady,
            "activate" => Self::Activate,
            "finishing" => Self::Finishing,
            "check-config" => Self::Config,
            "check-hub" => Self::Hub,
            "check-chat" => Self::Chat,
            "repair" => Self::Repair,
            _ => {
                let digits = token.strip_prefix("omp-download ")?;
                if digits.len() > 3 || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                Self::Download(digits.parse().ok().filter(|&n| n <= 100)?)
            }
        })
    }

    pub(crate) fn caption(self, korean: bool) -> &'static str {
        let (en, ko) = match self {
            Self::Manifest => (
                "Getting the release manifest",
                "설치 파일 목록을 받고 있어요",
            ),
            Self::Signature => (
                "Checking the release signature",
                "배포 서명을 확인하고 있어요",
            ),
            Self::Binary => (
                "Downloading and checking Cataly",
                "Cataly를 내려받아 확인하고 있어요",
            ),
            Self::Bridge => ("Checking the OMP bridge", "OMP 연결 파일을 확인하고 있어요"),
            Self::OmpCheck => (
                "Checking the installed OMP version",
                "이 PC에 있는 OMP 버전을 확인하고 있어요",
            ),
            Self::Download(_) => ("Downloading OMP", "OMP 다운로드"),
            Self::Verify => (
                "Verifying the OMP download",
                "내려받은 OMP가 안전한지 확인하고 있어요",
            ),
            Self::OmpReady => ("OMP is ready", "OMP 준비가 끝났어요"),
            Self::Activate => (
                "Installing Cataly and checking existing files",
                "기존 파일을 확인하고 Cataly를 설치하고 있어요",
            ),
            Self::Finishing => (
                "Finishing Windows setup",
                "Windows 설정을 마무리하고 있어요",
            ),
            Self::Config => (
                "Checking your saved settings",
                "저장된 설정을 확인하고 있어요",
            ),
            Self::Hub => (
                "Checking the hub connection",
                "Cataly가 응답하는지 확인하고 있어요",
            ),
            Self::Chat => (
                "Checking Discord and chat",
                "Discord와 채팅 상태를 확인하고 있어요",
            ),
            Self::Repair => (
                "Recovering with your saved settings",
                "저장된 설정으로 복구하고 있어요",
            ),
        };
        if korean { ko } else { en }
    }

    /// The optional 331 MB download dominates the transfer. Reserve most of the bar
    /// for actual bytes when selected, and never equate a full download with success.
    pub(crate) fn installation(self, with_omp: bool) -> Option<u32> {
        Some(match self {
            Self::Manifest => 0,
            Self::Signature => 2,
            Self::Binary => 4,
            Self::Bridge => {
                if with_omp {
                    12
                } else {
                    65
                }
            }
            Self::OmpCheck if with_omp => 14,
            Self::Download(n) if with_omp => 14 + n * 3 / 4,
            Self::Verify | Self::OmpReady if with_omp => 89,
            Self::Activate => {
                if with_omp {
                    90
                } else {
                    75
                }
            }
            Self::Finishing => 97,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Report {
    Ready,
    Setup,
    Config,
    Stale,
    Bridge,
    Conflict,
    HubOff,
    Timeout,
    Version,
    Omp,
    Discord,
    ChatOff,
    Busy,
    Blocked,
    Starting,
    Failed,
    Legacy,
    Damaged,
    Retiring,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Remove,
    Recover,
    Configure,
    Install,
    Recheck,
}

impl Report {
    pub(crate) fn parse(token: &str) -> Option<Self> {
        Some(match token {
            "ready" => Self::Ready,
            "setup" => Self::Setup,
            "config" => Self::Config,
            "stale" => Self::Stale,
            "bridge" => Self::Bridge,
            "bridge-conflict" => Self::Conflict,
            "hub-off" => Self::HubOff,
            "hub-timeout" => Self::Timeout,
            "version" => Self::Version,
            "omp" => Self::Omp,
            "discord" => Self::Discord,
            "chat-off" => Self::ChatOff,
            "busy" => Self::Busy,
            "blocked" => Self::Blocked,
            "starting" => Self::Starting,
            "failed" => Self::Failed,
            _ => return None,
        })
    }

    pub(crate) fn action(self) -> Action {
        match self {
            Self::Stale | Self::Bridge | Self::HubOff | Self::ChatOff => Action::Recover,
            Self::Setup | Self::Omp | Self::Discord => Action::Configure,
            Self::Legacy | Self::Damaged => Action::Install,
            Self::Retiring => Action::Remove,
            _ => Action::Recheck,
        }
    }

    pub(crate) fn message(self, korean: bool) -> (&'static str, &'static str) {
        if korean {
            self.korean()
        } else {
            self.english()
        }
    }

    fn korean(self) -> (&'static str, &'static str) {
        match self {
            Self::Retiring => (
                "제거가 아직 끝나지 않았어요",
                "다른 Cataly 창을 닫은 뒤 다시 검사하세요.\n계속 이 화면이 보이면 제거를 마친 뒤 재설치하세요.",
            ),
            Self::Ready => (
                "채팅할 준비가 됐어요",
                "상황판이 아닌 대화방(보통 #cataly)에 말을 걸어 보세요.\n설치 프로그램은 확인용 메시지를 보내지 않았어요.",
            ),
            Self::Setup => (
                "연결 설정이 필요해요",
                "AI 계정과 Discord 서버를 연결하고 사용할 모델을 골라 주세요.",
            ),
            Self::Config => (
                "설정 파일을 읽지 못했어요",
                "기존 설정을 덮어쓰지 않았어요. config.toml의 형식과 읽기 권한을 확인하세요.",
            ),
            Self::Stale => (
                "저장한 설정이 적용되지 않았어요",
                "저장된 설정을 다시 적용하고 채팅 상태를 확인할 수 있어요.",
            ),
            Self::Bridge => (
                "OMP 연결 파일이 없어요",
                "설치 기록을 확인해 누락된 연결 파일을 복원할 수 있어요.",
            ),
            Self::Conflict => (
                "OMP 연결 파일을 확인해야 해요",
                "내용이나 권한이 다른 파일은 덮어쓰지 않아요.\n기존 cataly.ts와 파일 권한을 확인하세요.",
            ),
            Self::HubOff => (
                "Cataly가 실행되고 있지 않아요",
                "저장된 설정으로 Cataly를 다시 시작하고 채팅을 확인할 수 있어요.",
            ),
            Self::Timeout => (
                "Cataly가 응답하지 않아요",
                "진행 중인 작업을 보호하려고 강제로 종료하지 않았어요.\n다시 검사해도 같으면 작업을 저장하고 Windows에 다시 로그인하세요.",
            ),
            Self::Version => (
                "실행 중인 버전이 달라요",
                "작업을 마친 뒤 실행 중인 Cataly를 닫고 이 창에서 다시 검사하세요.",
            ),
            Self::Omp => (
                "채팅에 필요한 OMP를 확인해 주세요",
                "OMP를 찾지 못했거나 버전 확인에 실패했어요.\n연결 설정에서 기존 OMP를 확인하거나 호환 버전을 받으세요.",
            ),
            Self::Discord => (
                "Discord 연결을 확인해 주세요",
                "네트워크와 봇 권한을 확인하세요. 연결 설정에서 봇과 서버를 다시 연결할 수 있어요.",
            ),
            Self::ChatOff => (
                "Cataly는 실행 중이지만 채팅이 꺼져 있어요",
                "이전 대화를 버리지 않고 채팅을 다시 시작할 수 있어요.",
            ),
            Self::Busy => (
                "Cataly가 작업 중이에요",
                "현재 작업은 중단하지 않았어요. 작업이 끝나면 다시 검사하세요.",
            ),
            Self::Blocked => (
                "채팅이 확인을 기다리고 있어요",
                "로그인, 사용 한도와 승인 요청을 확인하세요. 보류된 대화를 강제로 재개하지 않아요.",
            ),
            Self::Starting => (
                "아직 연결을 준비하고 있어요",
                "시작이 끝날 때까지 조금 기다렸다가 다시 검사하세요.",
            ),
            Self::Failed => (
                "상태를 확인하지 못했어요",
                "검사를 다시 시도하세요. 계속 실패하면 설치 복구를 선택하세요.",
            ),
            Self::Legacy => (
                "상태 검사를 지원하지 않는 버전이에요",
                "새 버전으로 업데이트하면 이 창에서 채팅 문제를 진단할 수 있어요.",
            ),
            Self::Damaged => (
                "설치 파일을 확인하지 못했어요",
                "설치가 중단됐거나 파일을 읽지 못했어요.\nCatalyData를 지우지 말고 서명된 파일로 설치를 복구하세요.",
            ),
        }
    }

    fn english(self) -> (&'static str, &'static str) {
        match self {
            Self::Retiring => (
                "Removal is pending",
                "Close other Cataly windows and check again.\nIf this persists, finish removal before reinstalling.",
            ),
            Self::Ready => (
                "Chat is ready",
                "Try your home channel (usually #cataly), not the status panel.\nSetup didn’t send a test message.",
            ),
            Self::Setup => (
                "Finish connecting Cataly",
                "Connect your AI account and Discord server and choose a model.",
            ),
            Self::Config => (
                "Couldn’t read your settings",
                "Check the format and permissions of config.toml. We did not overwrite it.",
            ),
            Self::Stale => (
                "Settings are out of date",
                "Reapply your saved settings and check chat again.",
            ),
            Self::Bridge => (
                "The OMP bridge is missing",
                "Restore the missing bridge from your verified installation.",
            ),
            Self::Conflict => (
                "Check the OMP bridge",
                "Check the contents and permissions of cataly.ts. Setup won’t replace a different or unreadable file.",
            ),
            Self::HubOff => (
                "Cataly isn’t running",
                "Start Cataly with your saved settings and check chat again.",
            ),
            Self::Timeout => (
                "Cataly isn’t responding",
                "To protect your work we didn’t force it to stop. Check again. If it persists, save your work and sign out of Windows, then sign back in.",
            ),
            Self::Version => (
                "Another version is running",
                "Finish your work, close the running Cataly and check again.",
            ),
            Self::Omp => (
                "Chat needs a working OMP",
                "OMP is missing or couldn’t be verified. Use connection setup to check OMP or get a compatible copy.",
            ),
            Self::Discord => (
                "Check the Discord connection",
                "Check your network and bot permissions. Connection setup can reconnect your bot and server.",
            ),
            Self::ChatOff => (
                "Cataly is running, but chat is off",
                "Resume chat without discarding your previous conversation.",
            ),
            Self::Busy => (
                "Cataly is working",
                "Your work was not interrupted. Check again once it’s finished.",
            ),
            Self::Blocked => (
                "Chat needs your attention",
                "Check sign-in, account limits and pending approvals. Setup won’t override a hold.",
            ),
            Self::Starting => (
                "Still getting ready",
                "Allow startup to finish, then check again.",
            ),
            Self::Failed => (
                "Couldn’t finish the check",
                "Check again. If the problem persists, choose Install / Update.",
            ),
            Self::Legacy => (
                "This version can’t run a health check",
                "Update Cataly to diagnose chat problems here.",
            ),
            Self::Damaged => (
                "Couldn’t verify the installation",
                "Files may be missing or unreadable. Keep CatalyData and repair using a signed release.",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_progress_is_monotonic_and_cannot_claim_success() {
        for with_omp in [false, true] {
            let stages = [
                Progress::Manifest,
                Progress::Signature,
                Progress::Binary,
                Progress::Bridge,
                Progress::OmpCheck,
                Progress::Download(0),
                Progress::Download(57),
                Progress::Download(100),
                Progress::Verify,
                Progress::OmpReady,
                Progress::Activate,
                Progress::Finishing,
            ];
            let values: Vec<_> = stages
                .iter()
                .filter_map(|p| p.installation(with_omp))
                .collect();
            assert!(values.is_sorted());
            assert!(values.last().is_some_and(|n| *n < 100));
            if with_omp {
                let start = Progress::Download(0).installation(true).unwrap();
                let end = Progress::Download(100).installation(true).unwrap();
                assert!(end - start > 50);
                assert!(end < Progress::Finishing.installation(true).unwrap());
            } else {
                assert!(Progress::Download(57).installation(false).is_none());
            }
        }
    }

    #[test]
    fn invalid_records_cannot_signal_success_or_auto_resume() {
        // Only the local uninstall marker may offer this action, never a child record.
        assert_eq!(Report::parse("retiring"), None);
        assert_eq!(Report::Retiring.action(), Action::Remove);
        for token in [
            "omp-download 101",
            "omp-download +1",
            "omp-download 2%",
            "ready",
            "finished",
        ] {
            assert_eq!(Progress::parse(token), None);
        }
        assert_eq!(Report::parse("ready\n"), None);
        for token in [
            "busy",
            "blocked",
            "hub-timeout",
            "bridge-conflict",
            "config",
        ] {
            assert_eq!(Report::parse(token).unwrap().action(), Action::Recheck);
        }
    }
}
