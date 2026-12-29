# OS 別の導入と更新

## 配布版を使う

### macOS（Apple Silicon）

#### Homebrew でインストール

```sh
brew install --cask mizucopo/tap/video-overlap-merger
```

FFmpeg と ffprobe は依存関係としてインストールされるため、個別のインストールは不要です。インストール後、Finder の「アプリケーション」フォルダから `Video Overlap Merger.app` を開きます。

#### ZIP でインストール

1. FFmpeg と ffprobe を別途インストールします。Homebrew で用意する場合は `brew install ffmpeg` を実行します。
2. GitHub Releases の Assets から `video-overlap-merger-<バージョン>-macos-arm64.zip` をダウンロードします。 [最新リリース](https://github.com/mizucopo/video-overlap-merger/releases/latest)
3. ZIP を展開し、`Video Overlap Merger.app` を「アプリケーション」フォルダに移してから開きます。

どちらの配布版もアドホック署名です。macOS が初回起動時に確認を求める場合は、配布元が信頼できることを確認してから、Apple の案内に沿って開いてください。 [Mac でアプリを安全に開く](https://support.apple.com/en-us/102445)

### Windows（x64・ARM64）

1. [FFmpeg Builds](https://github.com/FFmpeg-Builds/FFmpeg-Builds/releases) で、x64 は `win64-gpl`、ARM64 は `winarm64-gpl` の ZIP を選びます。CI では H.264（`libx264`）と AAC に対応する FFmpeg 8.1 系を使っています。
2. ZIP を展開し、`ffmpeg.exe` と `ffprobe.exe` のある `bin` フォルダをユーザー環境変数 `Path` に追加します。新しい PowerShell で `ffmpeg -version` と `ffprobe -version` を確認してください。
3. [GitHub Releases](https://github.com/mizucopo/video-overlap-merger/releases) で Windows 版を含むリリースの Assets から、`video-overlap-merger-<バージョン>-windows-x64.zip` または `video-overlap-merger-<バージョン>-windows-arm64.zip` をダウンロードします。展開して `video-overlap-merger.exe` を開きます。
4. WebView2 Runtime がない場合は、[Microsoft の配布ページ](https://developer.microsoft.com/ja-jp/microsoft-edge/webview2/#download)から Evergreen Runtime をインストールしてください。

ファイルの同一性確認と上書きしない書き出しのため、動画の読み込みと保存には NTFS のフォルダを使用してください。クラウド同期のプレースホルダーなどの再解析ポイントは検索から除外し、警告に表示します。

### Linux（x86_64）

Ubuntu 22.04 x86_64 でビルドしています。デスクトップ環境に WebKitGTK 4.1、GTK 3、libxdo、FFmpeg と ffprobe が必要です。AppImage には H.264 映像と AAC 音声のプレビューに必要な GStreamer プラグインを同梱します。

```sh
sudo apt update
sudo apt install libwebkit2gtk-4.1-0 libgtk-3-0 libxdo3 ffmpeg libfuse2
```

[最新リリース](https://github.com/mizucopo/video-overlap-merger/releases/latest) の Assets から `video-overlap-merger-<バージョン>-linux-x86_64.zip` をダウンロードして展開します。中の AppImage を `video-overlap-merger.AppImage` に改名し、展開先で実行権限を付けて起動します。FFmpeg と ffprobe は `PATH` から探します。

```sh
chmod +x video-overlap-merger.AppImage
./video-overlap-merger.AppImage
```

### アプリの更新

起動時に新しい安定版があるか確認します。メイン画面の右下にあるバージョンをクリックすると、スキップした版も含めて手動で確認できます。バージョンは検索中やオフラインでも表示されます。

更新画面で「あとで」を選ぶと次回起動時に再確認し、「このバージョンはスキップ」を選ぶとその版の通知を止めます。

**Homebrew でインストールした場合**は、`brew upgrade --cask video-overlap-merger` で更新します。

**ZIP でインストールした場合**は、次の手順で更新します。アプリの入れ替えや再起動は自動では行いません。

1. 更新画面の「ダウンロード」で ZIP の保存先を選び、保存が完了したら新しいフォルダに展開します。
2. 作業を保存して現在のアプリを終了します。展開先から macOS では `.app`、Windows では `.exe`、Linux では実行権限を付けた `.AppImage` を起動します。
3. メイン画面の右下でバージョンを確認し、設定が引き継がれていることを確かめます。

1.0.0 より前の版では、アプリから新しいリリースを取得できません。関連文書の「更新画面と配布 ZIP の保存」をご覧ください。

## 関連文書

- [更新画面と配布 ZIP の保存](tauri-updater.md)
