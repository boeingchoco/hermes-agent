// Personal build: Hermes Light for Windows x64 (NSIS .exe), assembled on Linux without Wine.
// Upstream packages Windows on Windows only; this stages the win32 inputs itself.
// Usage: HERMES_LIGHT_HUD_EXE=<hud-modifier-monitor.exe> node scripts/build-light-win-on-linux.mjs
import { execFileSync } from 'node:child_process'
import { chmodSync, copyFileSync, existsSync, mkdirSync, realpathSync, rmSync } from 'node:fs'
import { createRequire } from 'node:module'
import path from 'node:path'
import { pathToFileURL } from 'node:url'

const app = path.resolve(import.meta.dirname, '..')
const source = path.resolve(app, '../..')
const platform = 'win32'
const arch = 'x64'
const git = (...args) => execFileSync('git', args, { cwd: source, encoding: 'utf8' }).trim()
// The upstream commit this branch is based on, not wherever origin/main has moved since.
const upstream = git('merge-base', 'origin/main', 'HEAD').slice(0, 7)
const base = process.env.HERMES_LIGHT_BASE_VERSION
if (!/^\d+\.\d+\.\d+$/.test(base ?? '')) throw new Error('Set HERMES_LIGHT_BASE_VERSION, for example 1.0.8')

process.env.HERMES_DESKTOP_VARIANT = 'light'
process.env.HERMES_PAYLOAD_VERSION = `${base}-light.${upstream}`
const run = (script, args = []) =>
  execFileSync(process.execPath, [path.join(source, script), ...args], { cwd: app, stdio: 'inherit' })

const { stageNodePty, stageGetWindows, nativeTreeComplete } = await import('./stage-native-deps.mjs')
const { recordNativeInputs } = await import('./prepared-native-deps.mjs')
const nativeDeps = path.join(app, 'build/native-deps-win32-x64')
rmSync(nativeDeps, { recursive: true, force: true })
mkdirSync(nativeDeps, { recursive: true })
stageNodePty({ source, out: nativeDeps, platform, arch })
stageGetWindows({ source, out: nativeDeps, platform, arch })
const hud = process.env.HERMES_LIGHT_HUD_EXE
if (hud) {
  const target = path.join(nativeDeps, `native/${platform}-${arch}/hud-modifier-monitor.exe`)
  mkdirSync(path.dirname(target), { recursive: true })
  copyFileSync(hud, target)
  chmodSync(target, 0o755)
}
if (!nativeTreeComplete(nativeDeps, platform, arch)) throw new Error('Incomplete win32 native tree')
recordNativeInputs({ source, out: nativeDeps, platform, arch })

run('apps/desktop/scripts/write-build-stamp.mjs')
run('scripts/build/desktop.mjs', ['--source', source, '--icons', source, '--platform', platform,
  '--stamp', path.join(app, 'build/install-stamp.json'), '--native-deps', nativeDeps, '--out', path.join(app, 'dist')])

const require = createRequire(import.meta.url)
const builderRoot = path.dirname(path.dirname(realpathSync(require.resolve('electron-builder'))))
const libRoot = path.join(path.dirname(builderRoot), 'app-builder-lib')
const load = file => import(pathToFileURL(realpathSync(path.join(libRoot, 'dist', file))).href)

// NSIS writes its uninstaller by running the stub installer. Read it out of the stub instead of running Wine.
const { WineVmManager } = await load('vm/WineVm.js')
const { UninstallerReader } = await load('targets/win/nsis/nsisUtil.js')
WineVmManager.prototype.exec = async file => {
  const out = path.join(path.dirname(file), `${path.basename(file, 'exe')}__uninstaller.exe`)
  await UninstallerReader.exec(file, out)
  if (!existsSync(out)) throw new Error(`No uninstaller extracted from ${file}`)
  return ''
}

process.env.HERMES_PREPARED_NATIVE_DEPS = nativeDeps
const { build, Platform, Arch } = await import('electron-builder')
const config = { ...require('../electron-builder.config.cjs') }
// Upstream stamps the exe with rcedit (needs Wine); electron-builder writes the same icon and names itself.
delete config.afterExtract
Object.assign(config, {
  // The full app keeps hermes://.
  protocols: [],
  publish: null,
  extraMetadata: { ...config.extraMetadata, version: base },
  win: { ...config.win, target: ['nsis'], publish: null },
  nsis: {
    oneClick: true,
    perMachine: false,
    deleteAppDataOnUninstall: false,
    differentialPackage: false,
    artifactName: `Hermes-Light-Setup-${base}-${upstream}-x64.exe`
  }
})
const files = await build({
  projectDir: app,
  targets: Platform.WINDOWS.createTarget(['nsis'], Arch.x64),
  config,
  publish: 'never'
})
console.log(files.join('\n'))
