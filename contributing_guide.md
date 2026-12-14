# Contributing to Fluo

Thank you for your interest in contributing to **Fluo**! Fluo is an MIT-licensed, lightweight cross-platform browser with on-device Hy-MT2 (`llama.cpp` Vulkan) inline translation for Windows (Tauri v2 / Rust / Svelte / WebView2) and iOS (SwiftUI / Rust FFI).

## Ways to Contribute

- **Report a bug:** Open an issue using the [Bug Report](.github/ISSUE_TEMPLATE/bug_report.yml) template with your OS/device details and clear reproduction steps.
- **Report a translation issue:** Use the [Translation Error](.github/ISSUE_TEMPLATE/translation_error.yml) template for broken inline layouts, missing text, or Hy-MT2 translation bugs.
- **Suggest a feature:** Use the [Feature Request](.github/ISSUE_TEMPLATE/feature_request.yml) template.
- **Submit code or docs:** Look for issues labeled `good first issue` or open a focused pull request.

## Development Setup

### Prerequisites
- **Desktop (`tauri-app/`):**
  - [Rust](https://www.rust-lang.org/tools/install) (stable toolchain)
  - [Node.js](https://nodejs.org/) (LTS)
  - Windows WebView2 Runtime
- **iOS (`ios/`):**
  - macOS with Xcode
  - Rust toolchain with iOS targets (`aarch64-apple-ios`, `aarch64-apple-ios-sim`)
  - [XcodeGen](https://github.com/yonaskolb/XcodeGen) (uses `ios/project.yml`)

### Running Desktop Locally
```bash
git clone https://github.com/apple-out/Fluo.git
cd Fluo/tauri-app
npm install
npm run tauri dev
```

### Building iOS Locally
1. Build the Rust static library in `ios/rust-core/` (`cargo build --release --target aarch64-apple-ios`).
2. Generate the Xcode project from `ios/project.yml` using `xcodegen generate`.
3. Open the generated `.xcodeproj` in Xcode to build and test.

## Project Structure

- `tauri-app/src-tauri/src/` — Rust backend (`hy_mt2.rs`, `browser.rs`, `adblock.rs`, `db.rs`, inline JS scripts)
- `tauri-app/src/` — Svelte frontend UI and localization (`src/lib/i18n.svelte.ts`)
- `ios/FluoIOS/` — SwiftUI app, WebView integration, and localization (`Localization.swift`)
- `ios/rust-core/` — Shared Rust core and C header (`include/fluo_ios_core.h`) for iOS FFI
- `docs/` — Project landing page (`https://apple-out.github.io/Fluo/`)

## Pull Request Guidelines

1. Fork the repository and create a descriptive branch from `main` (e.g., `fix/inline-restore-spa` or `feat/glossary-import`).
2. Keep changes focused on a single issue or feature.
3. Ensure your changes build cleanly without introducing WebView2/WKWebView regressions or Rust FFI safety issues.
4. Update localization keys (`i18n.svelte.ts` / `Localization.swift`) or README translations (`en`, `ko`, `ja`, `zh-CN`) when adding user-facing UI text.
5. Link any related issue in your PR description (e.g., `Closes #12`).

## Security

Please **do not** report security vulnerabilities in public GitHub issues. Follow the disclosure process in [SECURITY.md](SECURITY.md).

## License

By contributing to Fluo, you agree that your contributions will be licensed under the [MIT License](LICENSE).