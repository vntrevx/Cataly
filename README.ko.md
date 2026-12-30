<p align="center">
  <img src="docs/cataly-portrait.webp" width="320" alt="Cataly 초상">
</p>

<h1 align="center">Cataly</h1>

<p align="center">
  <strong>채팅에 한 번 말하면, 내 컴퓨터의 내 OMP가 합니다. 위험한 일은 내 말을 기다립니다.</strong>
</p>

<p align="center">
  Cataly는 내 <a href="https://omp.sh">OMP</a>를 Discord에 올려 주는 작은 프로그램 하나입니다.
  한 번 말하면 내 컴퓨터에서 돌고, 위험한 일은 내 말을 기다립니다.
  Telegram과 Slack에서도 됩니다.
</p>

<p align="center">
  <a href="https://github.com/vntrevx/Cataly/releases/latest"><img alt="최신 릴리스" src="https://img.shields.io/github/v/release/vntrevx/Cataly?label=release&labelColor=2b2d33&color=c8102e"></a>
  <a href="https://www.npmjs.com/package/cataly"><img alt="npm" src="https://img.shields.io/npm/v/cataly?label=npm&labelColor=2b2d33&color=8b9099"></a>
  <a href="https://omp.sh"><img alt="OMP 19.1.1 이상" src="https://img.shields.io/badge/omp-%E2%89%A519.1.1-8b9099?labelColor=2b2d33"></a>
  <a href="LICENSE"><img alt="라이선스: MIT" src="https://img.shields.io/badge/license-MIT-8b9099?labelColor=2b2d33"></a>
</p>

<p align="center">
  <a href="https://cataly.dev/ko/"><strong>웹사이트</strong></a> ·
  <a href="#시작하기"><strong>시작하기</strong></a> ·
  <a href="#작동-방식"><strong>작동 방식</strong></a> ·
  <a href="#평소-사용"><strong>평소 사용</strong></a> ·
  <a href="#도움"><strong>도움</strong></a>
</p>

<p align="center">
  <a href="README.md">English</a> · <strong>한국어</strong>
</p>

## 할 수 있는 것

- **승인·질문 카드.** OMP가 권한을 물으면 Discord에 버튼 카드가 뜹니다. Cataly가 고를 것을
  물으면 선택지를 고르거나 질문 카드에 직접 답글을 달면 됩니다. 다른 요청과 첨부파일은
  질문의 답으로 처리하지 않습니다. 내가 누르거나 답한 것만 인정됩니다.
- **`#cataly-ops` 상황판.** 스스로 갱신되는 메시지 하나에 서버 부하, 돌고 있는 세션, 제공자
  사용량, 작업 상태가 보입니다. **담당자**에서 카테고리와 모델을 고르거나, 기본 대화방에서
  “개발 카테고리는 Opus가 맡아 줘”라고 말하세요. 카탈리가 작업 세션을 열어 감시 중인 채널에
  연결합니다. “카테고리별 담당자 보여 줘”, “개발 담당자 해제해 줘”도 됩니다.
- **음성 통화.** Discord 음성 채널에서 Cataly와 말로 대화합니다. 하루 시간과 비용 한도가 있습니다.
- **SSH로 다른 PC.** 내가 가진 다른 컴퓨터에서 일을 돌립니다. 호스트 키로 고정하고, 그 컴퓨터가
  꺼져 있으면 기다렸다가 돌아오면 이어 갑니다.
- **내 일 챙기기.** GitHub 저장소와 PR, 제공자 한도, 홈 백업, 명령으로 확인하는 새 메일, 상태
  점검. 알아둘 만한 것만 올립니다.
- **서명된 프로그램 하나.** 실행 파일 하나를 설치할 때 서명으로 확인하고, 순서대로 업데이트하며,
  새 버전이 응답하지 않으면 되돌립니다.
- **OMP 그대로.** Cataly는 고치지 않은 OMP를 그대로 씁니다. OMP 업데이트가 그대로 오고, 새 OMP
  릴리스마다 Cataly와 맞는지 테스트합니다.
- **끝은 확인한 뒤에.** 따로 도는 세션의 일은 Cataly가 돌린 검사와, 확인하지 못한 것의 목록과 함께
  돌아옵니다.

## 전화

막힌 질문에 답이 없으면 Cataly가 전화를 겁니다. 먼저 채팅에서 묻고, 정해 둔 시간(기본 30분,
`0s`로 정하면 바로)동안 답이 없을 때만 걸며, 그 방에 답을 쓰면 전화는 취소됩니다. 답이 없으면
일이 멈추는 질문, 예를 들어 배포 직전의 릴리스 승인이나 결제 확인 때 겁니다. 진행 보고, 완료
알림, 소식 때문에는 걸지 않습니다.

- 사용자 본인의 Twilio 계정(한국에서는 070 번호를 쓰는 한국AI통신이 낫습니다)과 OpenAI GPT-Live로 겁니다. 통화 시간대를 직접 정하며, 걸지 않는
  시간과 정말 급할 때만 거는 시간이 있습니다.
- Twilio는 통화 사이에 아무것도 돌지 않습니다. 통화마다 로컬 리스너와 `cloudflared` 퀵 터널을 열고 끝나면
  둘 다 닫습니다. 한국AI통신은 둘 다 필요 없고, 모든 연결이 내 컴퓨터에서 밖으로 나갑니다. `inbound = true`면
  Cataly가 070 회선을 잡고 있다가 주인님이 거는 전화를 받습니다.
- Cataly가 먼저 끊지 않습니다. 끝낼 때는 말씀하시거나 직접 끊으세요.
- 요청하시면 다른 사람에게 심부름 전화도 겁니다. 항상 주인님의 AI 비서라고 밝히고, 조용한 시간대,
  짧은 시간 제한, 하루 횟수 한도를 지킵니다. 스스로 걸지는 않습니다.
- 기록은 내 컴퓨터에만 남고 기본 30일 뒤 지웁니다. 음성은 녹음하지 않습니다.
- 기본값은 꺼짐입니다. Cataly에게 "전화 오게 세팅해줘"라고 하면 시간대, 키, 번호를 묻습니다.
  브라우저로 계정 준비까지 맡길 수도 있고, 돈이 드는 단계마다 먼저 묻습니다.

통화에는 두 제공자 모두 비용이 듭니다. 설정, 요금, 개인정보, 되돌리는 방법은
[전화 문서](docs/phone.md)(영문)를 보세요.

## 작동 방식

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/flow.ko-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset="docs/flow.ko-light.svg">
  <img src="docs/flow.ko-light.svg" width="100%" alt="다이어그램: Discord와 내 컴퓨터의 한 프로세스인 Cataly 허브가 이어지고, 허브가 내 OMP 세션을 돌리며 승인 카드, 상황판, 음성 통화, 다른 PC를 더합니다.">
</picture>

1. **Discord에 씁니다.** 설정 후 홈 방은 `#cataly`입니다. 내 컴퓨터에서 한 프로세스로 도는
   Cataly 허브는 내 글만 요청으로 받습니다.
2. **내 OMP가 일합니다.** Cataly는 오래 이어지는 OMP 세션 하나로 답합니다. 대부분은 직접 하고,
   나란히 할 부분은 OMP 자체 서브에이전트로 나눕니다. 스레드를 따로 원하는 일, 다른 PC가 필요한 일,
   재시작을 넘어 오래 가는 일은 자기 스레드를 가진 별도 작업 세션이 맡고, 편집에 필요하면 worktree도
   따로 씁니다.
3. **결과가 돌아옵니다.** 답, 파일, 스크린샷이 방이나 스레드로 옵니다. 돌던 세션은 재시작과
   업데이트 뒤에 이어지고, 일시 정지한 세션은 계속하라고 할 때까지 멈춰 있습니다.

## 통제권은 사용자에게

- Cataly는 사용자의 계정, OMP, 권한으로 일합니다. 사용자의 말 한마디면 됩니다. 한 번 말하면 다시
  묻지 않고 실행합니다. 스스로는 돈을 쓰거나, 지우거나, 공개하거나, 머지하거나, 배포하지 않습니다.
  사용자가 쓰지 않은 글은 지시로 받아들이지 않습니다.
- 브라우저와 컴퓨터 사용은 기본적으로 OMP 도구와 승인 설정을 따르므로 묻지 않고 실행할 수 있습니다.
  `eval`을 실행할 때마다 승인을 받으려면 대화는 `[cataly]`, 작업 세션은 `[work]`에
  `eval = "ask"`를 설정하세요. [설정 문서](docs/config.md)를 참고하세요.
- 설치만으로는 아무것도 실행하거나 설정하지 않습니다. `cataly setup`은 요약을 보여주고, 사용자가
  승인하기 전에는 아무것도 바꾸지 않습니다.
- 음성 통화에는 본인의 OpenAI·Gemini 키나 음성 사용 권한이 있는 Codex 구독을 씁니다.
  [음성 설정](docs/config.md#voice)을 적용하기 전에 하루 한도를 보여줍니다.

## Cataly가 하지 않는 것

- 스스로 일을 찾지 않습니다. 시킨 일만 합니다.
- 할 일을 찾으려고 매시간 모델을 깨우는 루프가 없습니다.
- 머지 게이트가 없습니다. 머지는 사용자가 말할 때 합니다.
- 옆에 늘 떠 있는 보조 세션이 없습니다.
- 터미널 멀티플렉서가 필요 없습니다.

## 시작하기

<table width="100%"><tr><td>

**Cataly 0.2.0은 새 제품입니다**

이 저장소의 v0.2.0 이전 릴리스와 npm `cataly` 0.2.0 이전 버전은 예전의 다른
제품입니다. 거기서 업데이트해도 설정이나 데이터는 옮겨오지 않습니다. npm 패키지를
업데이트하면 예전 명령은 사라지고 `cataly`로 바뀝니다. `cataly setup`으로 새로 시작하세요.

</td></tr></table>

### 요구 사항

- Linux(x64·arm64), macOS(Apple Silicon) 또는 Windows 11(x64). Windows에서는 WSL 없이
  `cataly.exe`와 공식 `omp.exe`를 실행합니다.
- [OMP](https://omp.sh) 19.1.1 이상
- Discord 봇(설정 과정에서 만드는 법을 안내합니다), 또는 Telegram이나 Slack 봇
- npm, Bun으로 설치할 때: `PATH`에 Node.js 18 이상

### 설치

하나를 고르세요.

```sh
curl -fsSL https://raw.githubusercontent.com/vntrevx/Cataly/main/install.sh | sh
```

```sh
npm install --global cataly
```

```sh
bun add --global cataly
```

`install.sh`는 최신 정식 릴리스를 받아 해시와 서명을 확인한 뒤 `~/.local/bin`에
`cataly`를 설치합니다. npm과 Bun은 `cataly` 패키지로 같은 실행 파일을 설치합니다.

어떤 방법으로 설치해도 Discord 음성 통화, [전화](docs/phone.md),
[Discord 실시간 상황판](docs/config.md#ops)이 포함됩니다. 음성 통화와 전화는 기본적으로 꺼져 있습니다.
상황판을 끄려면 `[ops]`에 `destination = ""`을 설정하세요.

0.3.0을 쓰고 있다면 다시 설치할 필요 없이 `cataly update`를 실행하세요.
0.3.0 Core에서 업데이트해도 음성 통화, 전화, 상황판은 직접 켤 때까지 꺼 둡니다.

**macOS:** arm64 터미널에서 설치하세요. npm이나 Bun을 쓸 때는 런타임도 arm64여야 합니다.
Intel Mac용 패키지는 [0.2.32](https://github.com/vntrevx/Cataly/releases/tag/v0.2.32)가 마지막입니다.
Apple Silicon용 파일은 Cataly가 서명한 체크섬으로 검증하며, Apple Developer ID 서명과 공증은
제공하지 않습니다. macOS에서 실행 승인이나 개인정보 보호 권한을 다시 요청할 수 있습니다.
별도 서명이 필요하면 소속 조직의 정책을 따르세요.

Apple Silicon에서 `cataly version --json`이 `darwin-x64`를 표시하면 Rosetta용 설치본입니다.
터미널만 바꿔도 기존 업데이트 명령은 계속 Intel용 파일을 찾습니다. 독립 설치판은 작업이
끝난 뒤 `uname -m`이 `arm64`인 터미널에서 새 `install.sh`를 실행하세요. Rosetta로 설치한
워커도 해당 Mac에서 직접 전환하세요. `darwin-arm64`로 바뀐 것을 확인한 뒤 이전 허브가
계속 실행 중이면 새 `cataly update`로 재시작을 마무리하세요.

[로그인 서비스](docs/config.md#cataly-service-enable)를 쓰려면 Bun이 `PATH`에
있어야 합니다. 서비스가 띄운 헤드리스 세션에 손쉬운 사용이나 화면 기록이 필요하면
macOS는 Bun의 권한을 확인합니다. 서비스 없이 터미널에서 `cataly hub`를 실행해도 됩니다.

**Windows:** [Cataly 설치 파일 다운로드](https://github.com/vntrevx/Cataly/releases/latest/download/cataly-windows-x64-setup.exe)를
누른 뒤, 받은 파일을 더블클릭하고 **설치**를 누르세요.
인터넷에 연결된 Windows 11 x64에서 이 파일 하나로 시작하세요. 현재 사용자에게만 설치하며
시작 메뉴에 **Cataly**를 추가하고 사용자 `Path`에 `cataly`를 등록합니다.
관리자 권한, WSL, Git, Node.js, npm, 명령어 입력은 필요 없습니다.

자동화할 때는 `npm install --global cataly` 또는 릴리스의 `install.ps1`을 사용하세요.

```powershell
.\install.ps1
```

PowerShell에서 시작 메뉴 바로가기와 제거 항목도 등록하려면 기본 설치 경로를 그대로 두고
`.\install.ps1 -RegisterSetup`을 실행하세요.

Windows용 설치 프로그램은 릴리스 서명을 검증한 뒤 `%LOCALAPPDATA%\Cataly`에 설치합니다.

1. 첫 화면에서 OMP를 먼저 준비할지 선택하세요. 선택하면 기존 버전을 확인하고 필요할 때만
   호환 버전(331 MB)을 별도로 받아 검증한 뒤 Cataly를 설치합니다. 기존 프로그램은 덮어쓰지 않아요.
   설치 진행률은 완료된 단계 기준이고, OMP 다운로드는 받은 용량 기준입니다. 30초 동안 새 소식이
   없으면 마지막 진행 정보가 언제 왔는지 표시합니다. 파일 설치가 끝나면 **계정 연결**을 누르세요.
   나중에 연결하려면 시작 메뉴의 **Cataly**를 여세요.
2. **Claude 로그인**(Anthropic) 또는 **ChatGPT 로그인**을 선택하고 브라우저에서 승인하세요.
   Claude에서 자동으로 돌아오지 않으면 마지막 리디렉션 주소나 인증 코드를 설치 창의 가려진
   입력란에 붙여 넣으세요. 비밀번호는 입력하지 마세요. 두 계정을 모두 쓰려면 첫 로그인 뒤
   다른 계정도 연결하세요. 로그인 정보는 OMP가 관리합니다. API 계정은 별도 요금이 발생할 수 있습니다.
3. **Claude (Anthropic)** 같은 서비스 카드에서 Discord에 답할 계정과 모델을 고르세요. 처음 설정할 때
   OMP에 **GPT-6.2 Sol**이 있으면 이 모델을 추천합니다. 원하는 카드가 보이지 않으면 다음 페이지를
   확인하세요. 채팅 없이 Discord를 연결하려면 **Discord 상황판만 연결**을 누르세요.
4. 안내에 따라 Discord 봇 토큰을 붙여 넣고 내 서버에 봇을 초대하세요. **저장하고 시작**을 누르세요.
   채팅 준비가 끝나면 **대화방 열기**를 눌러 대화방(보통 `#cataly`)에 메시지를 보내세요.
   꺼진 채팅을 다시 켜면 대기 중인 메시지도 처리될 수 있습니다. 상황판만 연결했다면
   설치 프로그램이 서버에서 상황판을 확인한 뒤 **Discord 상황판 열기**가 표시됩니다.

시작 메뉴에서 **Cataly**를 열면 설정을 바꾸지 않고 설치 파일, 실행 상태와 채팅을
확인합니다. 진단을 지원하지 않는 이전 버전은 먼저 업데이트하세요. **복구하고 시작**을 승인하면
필요에 따라 누락된 연결 파일을 복원하고 저장한 설정으로 Cataly와 채팅을 다시 시작한 뒤 결과를
확인합니다. 대기 메시지에 답하며 계정 사용량이 발생할 수 있습니다. 응답이 늦거나 작업 중인
프로세스는 강제로 종료하지 않습니다. 채팅 준비가 확인되면 **대화방 열기**로 바로 들어갈 수 있어요.
파일이 손상됐다면 **파일 복구**로 같은 버전을 다시 받으세요. 버전을 확인할 수 없으면 설치 파일을
다시 열고 **설치 복구**를 선택하세요. 시간이 초과돼도 작업이 계속될 수 있으니 잠시 기다린 뒤 다시 여세요.
`current` 폴더 충돌이 남아 있다면 안내에 따라 해당 폴더만 확인하세요. 설정과 토큰이 든
`CatalyData`는 지우지 마세요. `SHA256SUMS`가 없다는 오류가 나면 실행 파일 하나가 아니라 위 설치 파일을 사용하세요.

Windows 로그인 시 자동 실행은 처음 연결할 때 기본으로 선택됩니다. **최신 버전 설치**를 누르면
최신 정식 버전을 확인하고 실행 중인 허브를 새 버전으로 재시작합니다. OMP 버전을 바꾸라는 안내가
나오면 연결 설정에서 호환 버전을 선택해 저장한 뒤 업데이트하세요.
이전 설치에 시작 메뉴 항목이 없다면 위 설치 파일을 새로 받아 **업데이트**하세요.

**제거와 재설치:** **제어판 → 프로그램 및 기능 → Cataly → 제거**를 선택하세요. 시작 메뉴의
**Cataly → 제거** 또는 Windows **설정 → 앱 → 설치된 앱**에서도 같은 화면이 열립니다.
진행 중인 작업은 강제로 종료하지 않습니다. 창이 닫힌 뒤 Windows가 파일을 정리하고 결과를 알려 줍니다.

- **기본 제거:** 프로그램과 바로가기, 자동 실행, Cataly가 추가한 Path와 OMP 연결 파일을 정리합니다.
  다시 설치하면 기존 설정과 대화를 사용할 수 있습니다.
- **데이터도 삭제:** 확인란을 선택하고 다시 승인하면 기본 `CatalyData`의 설정, 토큰, 대화, 파일,
  백업과 Cataly가 설치한 전용 OMP 사본도 지웁니다. **되돌릴 수 없습니다.** 직접 설치한 OMP,
  공유 로그인, Discord 서버의 봇·채널·메시지는 삭제하지 않습니다.

새 로컬 세션은 기본적으로 터미널 없이 실행합니다. Tern에서 보려면 Tern을 열고
`[sessions]`에 `runtime = "tern"`을 설정하세요. 허브의 `Path`에 `tern.exe`가 없다면
같은 섹션의 `tern`에 실행 파일의 절대 경로를 지정하세요.
Windows SSH 워커는 일반 체크아웃과 격리된 빈 작업공간을 모두 지원합니다.

**계정 연결**에서 음성 통화도 설정할 수 있습니다. 기본값은 현재 설정 유지이며,
**음성 끄기**로 끌 수 있습니다. 제공자와 채널, 하루 통화 시간(분)을 지정하세요.
OpenAI와 Gemini는 API 키로 과금됩니다. 가려진 입력란에 키를 넣고 하루 비용 한도(미국 달러)를
확인하세요. **Codex 구독**은 음성을 지원하는 ChatGPT 구독을 사용합니다.
Codex CLI는 직접 설치해야 합니다. 설치돼 있지 않다면 **Codex 설치 방법**에서
[공식 안내](https://developers.openai.com/codex/cli/)를 보고 설치한 뒤 **다시 확인**을 누르세요.
**음성 설정 건너뛰기**를 누르면 기존 음성 설정을 유지하고 채팅 설정만 마칠 수 있습니다.
음성용 로그인이 필요하면 **ChatGPT 로그인**을 누르세요. 채팅용 OMP와는 로그인이
별개입니다. 자동 입장은 **자동으로 통화 시작**을 선택하세요. 마지막 화면에서 연결 상태를 확인할 수 있습니다.
**저장하고 시작**을 누르기 전에 제공자와 한도를 확인하세요. 글로만 대화할 때는 음성 키가 필요 없습니다.

### 처음 설정

```sh
cataly setup
```

봇 토큰을 묻고 초대 링크를 보여준 다음 나머지를 준비합니다. 홈 방 `#cataly`,
상태 방 `#cataly-ops`, 모델, 승인 버튼, 기본 작업을 준비합니다.
자동 실행에는 Linux에서 systemd, macOS에서 launchd를 사용합니다. Windows에서는
로그인 시 자동 실행을 선택하면 허브가 비정상 종료됐을 때 자동으로 다시 시작합니다.
직접 시작하려면
터미널에서 `cataly hub`를 실행하세요. 끝나면 `#cataly`에 글을 쓰세요.

첫 대화형 Discord 설정에서 음성을 끄거나 Codex 구독, OpenAI API, Gemini API 중 하나를 고릅니다.
Codex를 선택하면 자동 입장 여부도 묻습니다. 자동 입장을 켜면 지정한 음성 채널에 혼자 있을 때
대화를 시작하며 구독 한도를 사용합니다. 기본값은 `/voice start`로 직접 시작하는 방식입니다.
기존 설치에서 자동 입장을 켜려면 `cataly setup --voice on --voice-provider codex --voice-auto-join on`을
실행하세요. `/voice stop`은 현재 통화를 끕니다. 음성 작업 지시는 `/voice start work`로 따로 시작합니다.
API 방식은 키로 과금되며 기본 한도는 하루 30분, 3달러입니다. 글로만 대화할 때는 음성 키가 필요 없습니다.

### Google Gemini 사용하기

공식 [Antigravity CLI](https://antigravity.google/docs/cli)를 설치하고 `agy login`으로
로그인하세요. `agy models`에 Neon이 보이면 기존 대화방에서 “이번 작업만 Neon으로 새 작업
세션을 열어 줘. 모델은 `agy/gemini-4-neon:high`로 해 줘”라고 요청해 보세요.
이때 리드는 그대로입니다. 리드까지 바꾸려면 “리드를 네온으로 바꾸고 검토를 마저 해 줘”라고
말하세요. “리드를 GPT로 돌려 줘”라고 하면 반대로 전환합니다. 엔진이 바뀌면 같은 폴더의
새 대화에 최근 대화와 작업 요점만 넘기고, 이미 실행 중인 작업 세션은 그대로 둡니다.
[기본 모델 설정과 지원 범위](docs/config.md#google-antigravity)

## 평소 사용

| 명령 | 하는 일 |
| --- | --- |
| `cataly status [영역]` | 허브 상태를 봅니다. `chat`, `work`, 메신저 이름, `voice`, `jobs`, `workers`, `stats`로 자세히 봅니다. |
| `cataly health` | 아직 고칠 것과 고치는 방법을 알려줍니다. |
| `cataly update` | 허브를 순서대로 멈추고(작업 중인 세션은 끊지 않습니다) 새 버전을 설치한 뒤 다시 띄워 돌던 세션을 이어갑니다(일시 정지한 세션은 그대로 둡니다). 새 버전이 응답하지 않으면 되돌립니다. |
| `cataly rollback` | 이전 버전으로 돌아갑니다(`install.sh` 설치). |
| `cataly service disable` 후 `cataly uninstall` | 서비스와 프로그램을 지웁니다. 설정(`~/.config/cataly`)과 상태(`~/.local/state/cataly`)는 남깁니다. |

새 릴리스가 나오면 허브가 홈 방에 한 번 알려줍니다. npm이나 Bun으로 설치했다면
설치한 패키지 관리자로 업데이트합니다.

0.2.29 이하에서 `the release metadata is larger than 1 MiB` 오류가 나면
[최신 릴리스](https://github.com/vntrevx/Cataly/releases/latest)의 태그를 `v`까지 포함해
`cataly update --tag` 뒤에 붙여 실행하세요. 전체 목록 대신 그 버전만 조회합니다.

0.2.11로 업데이트하나요? [이전 이름은 이번 버전에서 경고와 함께 계속 쓸 수 있습니다](docs/config.md#names-in-0211).

<table width="100%"><tr><td>

**초기 버전**

가장 많이 쓰인 환경은 Linux x86_64이고, macOS와 arm64도 같은 테스트를 통과합니다. Discord(음성 포함)로는 매일 쓰고 있고,
Telegram과 Slack은 테스트는 통과했지만 실제 사용은 아직 적습니다.

</td></tr></table>

## 여러 대의 PC

허브 하나, 봇 하나로 다른 컴퓨터를 SSH(원하면 Tailscale 위)로 워커로 쓸 수 있습니다. 허브에서
`cataly worker add user@host`를 실행하면 다른 컴퓨터에서 실행할 `cataly worker init` 줄을 보여 줍니다. 그
줄은 허브의 키를 Cataly 워커 모드에만 허용하고 그 컴퓨터의 호스트 키 지문을 보여 줍니다. 그다음
`cataly worker add user@host --host-key SHA256:…`로 고정하고 연결을 확인합니다. 상태는
`cataly status workers`와 `cataly worker doctor`로 봅니다. 그곳의 작업 세션은 그 사용자의 권한으로
도구를 실행하므로 전용 OS 사용자를 권합니다. "linux-box에서" 해 달라고 하거나 그 컴퓨터에만 있는
플랫폼을 말하면 Cataly가 그곳에서 일을 시작합니다. 워커는 푸시된 커밋에서 자기 저장소 클론을 쓰므로 허브의 커밋 안 된 수정은 따라가지 않고,
스레드 첫 줄이 그렇게 알려 줍니다. 워커가 꺼져 있으면 일은 기다렸다가 연결되면 시작하고, 연결이 끊기면
워커가 돌아올 때 같은 세션에서 이어 갑니다.

디스크 사용량 확인처럼 저장소가 필요 없는 일은 워커를 지정하고 `workspace: "empty"`로 열 수 있습니다.
그 워커의 빈 폴더에서 작업하며, 닫았다가 다시 열어도 파일과 세션이 그대로 남습니다.

## 도움

문제나 아이디어는 [Issues](https://github.com/vntrevx/Cataly/issues)에 남겨주세요.
공개 글에는 토큰, ID, 개인 대화 내용을 넣지 마세요.

소스에서 빌드하거나 기여하려면 [CONTRIBUTING.md](CONTRIBUTING.md)를 보세요.

## 라이선스

Cataly는 [MIT 라이선스](LICENSE) 오픈소스이며, 소스는 이 저장소에 있습니다. 0.2.10까지의 릴리스는
GNU AGPL 3.0으로 배포됐습니다.
Cataly는 별도로 설치하는 [oh-my-pi (OMP)](https://github.com/can1357/oh-my-pi) 위에서
돌아갑니다. 서드파티 라이선스는 모든 릴리스의 `THIRD-PARTY-NOTICES-<target>.txt`에 들어 있습니다.
