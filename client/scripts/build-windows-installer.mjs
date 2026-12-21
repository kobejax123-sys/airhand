import { execFileSync } from "node:child_process";
import { copyFileSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const client = fileURLToPath(new URL("../", import.meta.url));
const setup = join(client, "setup");
const setupTarget = join(setup, "target");
const tauri = join(client, "src-tauri");
const target = "x86_64-pc-windows-msvc";
const setupExe = join(setupTarget, target, "release", "airhand-setup.exe");

function buildSetup(args = [], env = process.env) {
  execFileSync("cargo", ["build", "--release", "--target", target, "--target-dir", setupTarget, ...args], {
    cwd: setup,
    stdio: "inherit",
    env,
  });
}

if (process.argv[2] === "--prepare") {
  buildSetup();
  copyFileSync(setupExe, join(tauri, "windows", "airhand-uninstall-ui.exe"));
} else {
  const { version } = JSON.parse(readFileSync(join(tauri, "tauri.conf.json"), "utf8"));
  const tauriTarget = join(tauri, "target");
  const env = { ...process.env, CARGO_TARGET_DIR: tauriTarget };
  const cli = join(client, "node_modules", "@tauri-apps", "cli", "tauri.js");
  if (process.platform !== "win32" || process.arch !== "x64") {
    throw new Error("The Windows x64 installer must be built with x64 Node.js on Windows.");
  }
  execFileSync(process.execPath, [cli, "build"], { cwd: client, stdio: "inherit", env });

  const core = join(tauriTarget, "release", "bundle", "nsis", `Airhand_${version}_x64-setup.exe`);
  buildSetup(["--features", "embed-installer"], { ...env, AIRHAND_CORE_SETUP: core });
  const installer = join(setupTarget, `Airhand_${version}_windows-x64-setup.exe`);
  copyFileSync(setupExe, installer);
  console.log(installer);
}
