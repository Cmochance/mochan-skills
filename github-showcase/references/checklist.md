# Verification Checklist, Pitfalls & Reusable Commands

## 1. Seven Hard-Won Pitfalls (Check Every Item on `init` / `upgrade`)

| # | Pitfall | Prevention |
| :-: | :--- | :--- |
| 1 | **GitHub shows `Other / View license`** | Keep root `LICENSE` verbatim canonical SPDX (Licensee ≥ 98% similarity). Put multi-license exceptions (e.g., MPL-2.0) and third-party notices in root `NOTICE` + README License section. |
| 2 | **Broken links to local untracked folders** | Inventory with `git ls-files`, never bare `ls`. Confirm excluded local/untracked folder names do not appear anywhere in remote READMEs. |
| 3 | **Quick Start fails on a fresh machine** | Precede standalone `ln -sfn` / `cp` steps with `mkdir -p <parent>`. If default build targets rely on optional cloud accounts/templates, document the pure-local flag prominently alongside them. |
| 4 | **Over-broad technical claims** | Verify every syscall, library, count, and `.gitignore` rule in actual source code (e.g., distinguish total packages vs. user-facing CLIs vs. hook binaries; check `O_NOFOLLOW` vs. `lstat` per module; test `git check-ignore`). |
| 5 | **Link-checker blind spots** | Strip ```` ``` ````, `~~~`, and inline `` `code` `` spans; ignore `//` protocol-relative URLs; resolve leading `/` against repo root (not OS `/`) and reject escapes outside repo root; match nested badges `[![a](img)](url)`, single/double HTML quotes, balanced parens, and `decodeURIComponent`. |
| 6 | **Cropped text or corner watermark on Hero Banner** | Target `1280×640` (`2:1` PNG, `< 1 MB`). Leave ≥ 12% safe padding on all edges. After cropping/resizing, **always visually inspect via `read_file`** for spelling accuracy and clean corners. |
| 7 | **Broken/unsafe CI or unverified action SHAs** | Enforce `permissions: contents: read`, `timeout-minutes`, PR-only `cancel-in-progress`. Extract and run any inline YAML `run:` script verbatim locally before pushing. Never guess commit SHAs. |

---

## 2. Reusable Zero-Dependency Relative Link Checker (Node.js 18+)

Checks root docs plus top-level `<dir>/README.md` (customize `targets` / skip dirs as needed):

```bash
node --input-type=module -e '
import fs from "node:fs";
import path from "node:path";

const root = path.resolve(process.cwd());
const skipDirs = new Set(["archived", "node_modules", "target", "dist", "build"]);
const targets = [
  "README.md",
  "README.zh-CN.md",
  "README.en.md",
  "CONTRIBUTING.md",
  "SECURITY.md",
  "NOTICE",
].filter((f) => fs.existsSync(path.join(root, f)));

for (const ent of fs.readdirSync(root, { withFileTypes: true })) {
  if (!ent.isDirectory() || ent.name.startsWith(".") || skipDirs.has(ent.name)) continue;
  const sub = path.join(ent.name, "README.md");
  if (fs.existsSync(path.join(root, sub))) targets.push(sub);
}

const broken = [];
const mdDestRe = /\]\(((?:[^()\s]+|\([^()\s]*\))+)(?:\s+["\x27][^"\x27]*["\x27])?\)/g;
const htmlAttrRe = /\b(?:src|href)=["\x27]([^"\x27]+)["\x27]/g;
const isExternal = (u) =>
  !u ||
  u.startsWith("#") ||
  u.startsWith("//") ||
  /^(?:https?|mailto|file|conversation):/i.test(u) ||
  u.includes("<") ||
  u.includes(">");

for (const rel of targets) {
  const full = path.join(root, rel);
  const base = path.dirname(full);
  const stripped = fs
    .readFileSync(full, "utf8")
    .replace(/```[\s\S]*?```/g, "")
    .replace(/~~~[\s\S]*?~~~/g, "")
    .replace(/`[^`\n]+`/g, "");
  const candidates = [
    ...[...stripped.matchAll(mdDestRe)].map((m) => m[1].trim()),
    ...[...stripped.matchAll(htmlAttrRe)].map((m) => m[1].trim()),
  ];
  for (const raw of candidates) {
    if (isExternal(raw)) continue;
    let clean = raw.split("#")[0].split("?")[0];
    if (!clean || clean.includes("config.local.") || clean === ".env") continue;
    try {
      clean = decodeURIComponent(clean);
    } catch {
      broken.push(`${rel} -> ${raw} (invalid percent-encoding)`);
      continue;
    }
    if (clean === "/") {
      broken.push(`${rel} -> ${raw} (bare root link)`);
      continue;
    }
    const resolved = clean.startsWith("/")
      ? path.resolve(root, clean.slice(1))
      : path.resolve(base, clean);
    if (resolved !== root && !resolved.startsWith(root + path.sep)) {
      broken.push(`${rel} -> ${raw} (escapes repo root)`);
      continue;
    }
    if (!fs.existsSync(resolved)) {
      broken.push(`${rel} -> ${raw}`);
    }
  }
}

console.log(`Checked relative links across ${targets.length} documentation file(s).`);
if (broken.length > 0) {
  for (const b of broken) console.error(`BROKEN: ${b}`);
  process.exit(1);
}
'
```

---

## 3. YAML Syntax & Verbatim CI Step Checks (macOS / Linux)

```bash
# Compatible with macOS system Ruby 2.6+ (use YAML.safe_load, not safe_load_file)
/usr/bin/ruby -ryaml -e 'Dir.glob(".github/**/*.yml").sort.each { |f| YAML.safe_load(File.read(f), permitted_classes: [], aliases: false); puts "YAML OK: #{f}" }'

# Trailing whitespace / conflict markers check
git --no-pager diff --check
```

---

## 4. Hero Banner Prompt & macOS `sips` Crop Recipe (`16:9` → `1280×640`)

When requesting a banner via an image generator:
- Specify **exact text only** (repo name + 1 short subtitle line), clean palette matching the project's theme, minimalist geometric vector/glass aesthetic, **≥ 12% padding on all 4 sides**, and explicitly forbid fake code text, badges, watermarks, or extra words.
- If the generator returns `16:9` (e.g., `1376×768`):

```bash
# 1. Inspect dimensions (W × H)
sips -g pixelWidth -g pixelHeight hero_raw.jpg

# 2. Compute center-crop height for exact 2:1 ratio: crop_h = W / 2, offset_y = (H - crop_h) / 2
#    Example for 1376×768 -> crop_h = 688, offset_y = 40
sips -c 688 1376 --cropOffset 40 0 hero_raw.jpg --out hero_crop.png -s format png
sips -z 640 1280 hero_crop.png --out assets/hero.png
rm -f hero_crop.png

# 3. Verify dimensions (1280×640) and size (< 1 MB for GitHub Social Preview)
sips -g pixelWidth -g pixelHeight assets/hero.png
ls -lh assets/hero.png
```

- **Always run `read_file` on `assets/hero.png`** afterward to confirm zero spelling typos, clean margins, and no corner artifacts.

---

## 5. When to Run `sync` Mode (`ALWAYS` vs. `OPTIONAL`)

- **`ALWAYS`**: adding/removing/archiving a module or plugin; changing CLI binary names, install commands, required runtimes, or env vars; adding/changing third-party licenses (`NOTICE`); changing CI workflow filenames linked by badges.
- **`OPTIONAL` (skip unless requested)**: internal refactors with unchanged public surface, minor bug fixes, unit-test-only changes, comment tweaks.
