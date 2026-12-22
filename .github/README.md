# Hermes Light for Windows (unofficial)

A personal build of the remote-only Hermes Desktop client for Windows, packaged on Linux. It connects to a Hermes agent that already runs on another machine and has no local agent or Python runtime of its own.

This is an unofficial branch of [NousResearch/hermes-agent](https://github.com/NousResearch/hermes-agent). Nous Research does not publish or support it. For the official app and documentation, see the [original README](../README.md).

[한국어](#한국어)

## What is different

Upstream already has a `light` build target but does not publish it. This branch adds a small patch on top of `main`:

- **Runs beside the full app.** Light keeps its own settings folder (`%APPDATA%\HermesLight`), so both apps can be open at once.
- **Remote only.** Light ignores a Hermes runtime installed on the same PC.
- **Leaves `hermes://` links alone.** They keep opening in the full app.
- **Builds a Windows installer on Linux.** [`build-light-win-on-linux.mjs`](../apps/desktop/scripts/build-light-win-on-linux.mjs) produces an NSIS `.exe` without Wine.

## Good to know

- Windows x64 only. It has been installed and connected to a remote gateway on one Windows 11 PC.
- The installer is unsigned, so Windows may show a warning.
- There are no automatic updates. A new version means building again.
- Saved gateway connections are shared with the full app. Removing one in Light removes it there too.

## Build

You need Linux x64, Git, Docker, Node.js 26 or later, and the pnpm version pinned in `pm/lock.json` (12.15.0 at the time of writing).

```bash
git clone https://github.com/NousResearch/hermes-agent.git
cd hermes-agent
git remote add light https://github.com/boeingchoco/hermes-agent.git
git fetch light fix/hermes-optimize
git switch -c fix/hermes-optimize light/fix/hermes-optimize
pnpm install --frozen-lockfile
```

Download the Windows version of the `get-windows` native module:

```bash
PRE_GYP=$(realpath node_modules/.pnpm/@mapbox+node-pre-gyp*/node_modules/@mapbox/node-pre-gyp/bin/node-pre-gyp)
(cd node_modules/.pnpm/get-windows@*/node_modules/get-windows &&
  node "$PRE_GYP" install --target_platform=win32 --target_arch=x64 --target_libc=unknown)
```

Compile the small Windows helper:

```bash
mkdir -p ~/hermes-light-hud
docker run --rm -u "$(id -u):$(id -g)" \
  -v "$PWD/apps/desktop/electron/native:/src:ro" -v ~/hermes-light-hud:/out mono:6.12 \
  mcs -target:exe -platform:anycpu -optimize+ -r:System.Windows.Forms.dll \
  -out:/out/hud-modifier-monitor.exe \
  /src/hud-modifier-monitor-win.cs /src/hud-modifier-gesture.cs
```

Build the installer. `HERMES_LIGHT_BASE_VERSION` is the version number the app shows.

```bash
cd apps/desktop
HERMES_LIGHT_BASE_VERSION=1.0.8 \
HERMES_LIGHT_HUD_EXE=~/hermes-light-hud/hud-modifier-monitor.exe \
node scripts/build-light-win-on-linux.mjs
```

The installer appears in `apps/desktop/release/`.

## License

MIT, the same as upstream. See [LICENSE](../LICENSE).

---

## 한국어

다른 컴퓨터에서 돌아가는 Hermes에 원격으로 연결해서 쓰는 윈도우용 데스크톱 앱이다. 로컬 에이전트와 Python 런타임은 들어 있지 않다. 개인이 만든 비공식 빌드이고, Nous Research가 배포하거나 지원하지 않는다.

원본 저장소에도 `light` 빌드 대상이 있지만 배포되지는 않는다. 이 브랜치에서 바꾼 점은 네 가지다.

- 설정 폴더를 따로 써서 정식 앱과 동시에 켤 수 있다.
- 같은 PC에 Hermes가 설치돼 있어도 쓰지 않고 원격으로만 연결한다.
- `hermes://` 링크는 계속 정식 앱에서 열린다.
- 리눅스에서 Wine 없이 윈도우 설치 파일(`.exe`)을 만든다.

알아둘 점:

- 윈도우 x64 전용이다. 윈도우 11 PC 한 대에서 설치와 원격 연결을 확인했다.
- 서명이 없어서 설치할 때 윈도우가 경고를 띄울 수 있다.
- 자동 업데이트가 없다. 새 버전은 다시 빌드해야 한다.
- 저장된 연결은 정식 앱과 함께 쓴다. Light에서 지우면 정식 앱에서도 지워진다.

빌드 방법은 위의 [Build](#build)를 따라 하면 된다. 라이선스는 원본과 같은 MIT다.
