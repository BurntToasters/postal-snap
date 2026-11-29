import { readFile } from "node:fs/promises";
import { extname, join } from "node:path";
import { filesRecursively } from "./lib/artifacts.js";
import { root } from "./lib/paths.js";

const roots = [join(root, "src"), join(root, "src-tauri/src")];
const forbidden = [
  /@tauri-apps\/plugin-shell/,
  /std::process::Command/,
  /tokio::process/,
  /Command::new\s*\(/,
];
// Reviewed exceptions: each snippet must occur exactly once in its file.
// update_relaunch.rs: macOS relaunch helper with fixed binaries and argv-only
// paths; Tauri's restart uses `open -n`, which adds a second Dock tile.
// pdf_preview.rs: the renderer starts only this app's current executable with
// a private worker switch. Its test harness starts only the current test exe.
const exceptions = new Map([
  [join(root, "src-tauri/src/update_relaunch.rs"), ['Command::new("/bin/sh")']],
  [
    join(root, "src-tauri/src/pdf_preview.rs"),
    [
      "use tokio::process::Command;",
      "let executable = std::env::current_exe().map_err(|_| PDF_UNAVAILABLE.to_string())?;\n        let mut command = Command::new(executable);",
      "let executable = std::env::current_exe().unwrap();\n        let mut command = Command::new(executable);",
    ],
  ],
]);
const violations = [];
for (const directory of roots) {
  for (const path of await filesRecursively(directory)) {
    if (!new Set([".ts", ".tsx", ".rs"]).has(extname(path))) continue;
    let source = (await readFile(path, "utf8")).replace(/\r\n/g, "\n");
    const allowed = exceptions.get(path) ?? [];
    let invalidException = false;
    for (const snippet of allowed) {
      if (source.split(snippet).length !== 2) {
        violations.push(`${path}: reviewed exception must occur exactly once`);
        invalidException = true;
      } else {
        source = source.replace(snippet, "");
      }
    }
    if (invalidException) continue;
    for (const pattern of forbidden) {
      if (pattern.test(source)) violations.push(`${path}: ${pattern}`);
    }
  }
}
if (violations.length) {
  throw new Error(
    `Production code may not spawn arbitrary processes:\n${violations.join("\n")}`,
  );
}
console.log("Native process policy passed.");
