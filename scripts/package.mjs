// Runs after `tauri build`: copies Etchy.app to the project root and wraps it
// in an installer image, Etchy_<version>_<cpu>.dmg, next to it.
//
// The image is made here with hdiutil rather than by Tauri's dmg bundler, whose
// volume icon shows up as a stray .VolumeIcon.icns on top of the app for anyone
// who has hidden files visible in Finder.
import { execFileSync } from "node:child_process";
import { cpSync, existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const app = "src-tauri/target/release/bundle/macos/Etchy.app";
if (!existsSync(app)) {
  console.error(`No app bundle at ${app}; nothing packaged.`);
  process.exit(1);
}
const copyApp = (to) => cpSync(app, to, { recursive: true, verbatimSymlinks: true });

rmSync("Etchy.app", { recursive: true, force: true });
copyApp("Etchy.app");
console.log("Copied to ./Etchy.app");

const { version } = JSON.parse(readFileSync("package.json", "utf8"));
const cpu = process.arch === "arm64" ? "aarch64" : process.arch;
const dmg = `Etchy_${version}_${cpu}.dmg`;
for (const old of readdirSync(".").filter((f) => /^Etchy_.*\.dmg$/.test(f))) rmSync(old);

// The image holds the app and a shortcut to /Applications to drag it onto.
const stage = mkdtempSync(join(tmpdir(), "etchy-dmg-"));
try {
  copyApp(join(stage, "Etchy.app"));
  symlinkSync("/Applications", join(stage, "Applications"));
  execFileSync("hdiutil", ["create", "-volname", "Etchy", "-srcfolder", stage, "-fs", "HFS+", "-format", "UDZO", "-quiet", dmg]);
  console.log(`Built ./${dmg}`);
} finally {
  rmSync(stage, { recursive: true, force: true });
}
