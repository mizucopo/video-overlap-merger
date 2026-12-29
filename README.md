# Video Overlap Merger

指定フォルダの動画を比較し、重複区間を一度だけ残しながら各動画の固有区間を 1 本にまとめる macOS・Windows・Linux 向けデスクトップアプリです。比較プレビューで一致区間を確認でき、可能な限り再エンコードを避けます。

![Video Overlap Merger のメイン画面。左に重複候補、中央に比較プレビュー、右に出力設定、下に結合タイムライン](docs/images/main-screen.png)

現行フロントエンドを検索前の状態で、端末の操作を行わずに撮影した画面です。

## インストール

[GitHub Releases の最新版](https://github.com/mizucopo/video-overlap-merger/releases/latest) の Assets から環境に合う ZIP を選びます。

| 環境                | ZIP の末尾                          | 起動方法                                                              |
| ------------------- | ----------------------------------- | --------------------------------------------------------------------- |
| Apple Silicon Mac   | macos-arm64.zip                     | 展開した .app を「アプリケーション」に移して開く                      |
| Windows x64 / ARM64 | windows-x64.zip / windows-arm64.zip | 展開した .exe を開く。WebView2 Runtime が必要                         |
| Linux x86_64        | linux-x86_64.zip                    | 展開した AppImage を起動。WebKitGTK 4.1、GTK 3、libxdo、FUSE 2 が必要 |

Apple Silicon Mac は Homebrew でも導入できます（依存の FFmpeg と ffprobe は自動導入）。

```sh
brew install --cask mizucopo/tap/video-overlap-merger
```

ZIP 版では FFmpeg と ffprobe を別途用意します。詳細な導入、更新、対応ファイルシステムについては文書の「OS 別の導入と更新」を参照してください。

## 基本操作

1. 動画のフォルダを選び「検索」を押します。
2. 候補を選び、比較プレビューで一致区間や結合順を確認します。
3. 必要に応じて区間の映像・音声ソースを選びます。
4. 保存先とファイル名を確認して「方式を確認」を実行します。出力は MKV で、既存ファイルは上書きしません。
5. 結合結果を再生し、確認します。

検索の再開、GPU 支援、NAS・元動画整理の制約については「使い方」を参照してください。

## 文書

- [OS 別の導入と更新](docs/installation.md)
- [使い方](docs/usage.md)
- [開発環境と品質検証](docs/development.md)
- [エージェントの作業指針](AGENTS.md)
- [第三者ライセンス文書](docs/THIRD-PARTY-NOTICES.txt)
