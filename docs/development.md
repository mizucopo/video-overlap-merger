# 開発環境と品質検証

## macOS での開発・起動

Node.js 26（[.node-version](../.node-version)）、Rust stable、Xcode Command Line Tools、FFmpeg が必要です。Apple Silicon と Intel の Homebrew の標準パス、および `PATH` から `ffmpeg` と `ffprobe` を探します。

```sh
brew install ffmpeg
npm ci
npm run tauri -- dev
```

ローカルで macOS 用のアプリを作るには `npm run tauri -- build --bundles app` を実行します。品質チェックはリポジトリのルートで実行します。

```sh
npm run check
npm run test:coverage
python3 .github/scripts/check-credential-contract.py
```

### アプリアイコンの再生成

原本は `src-tauri/icons/app-icon.svg` です。編集後、`npm ci` を済ませたリポジトリのルートで、Tauri のバンドル設定が参照する 6 ファイルを更新します。

```sh
icon_dir=$(mktemp -d)
npm run tauri -- icon src-tauri/icons/app-icon.svg --output "$icon_dir" &&
  cp "$icon_dir/32x32.png" "$icon_dir/128x128.png" "$icon_dir/128x128@2x.png" \
    "$icon_dir/icon.icns" "$icon_dir/icon.ico" "$icon_dir/icon.png" src-tauri/icons/
```

## 関連文書

- [言語ツールと製品設定の境界](language-configuration.md)
- [Tauri GUI の共通部品](tauri-gui.md)
  - [認証情報の保管](tauri-credentials.md)
- [セキュリティ検査](security-checks.md)
- [Tauri 配布とネイティブ品質検証](native-distribution-configuration.md)
  - [ネイティブ PR 検証](native-pr-checks.md)
- [採番・公開の設定と復旧](release.md)
  - [Homebrew Tap への通知](homebrew-tap-notification.md)
