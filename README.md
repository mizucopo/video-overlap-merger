# Video Overlap Merger

指定フォルダの動画を比較し、重複区間を一度だけ残しながら、各動画の固有区間を 1 本にまとめる macOS・Windows・Linux アプリです。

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

[GitHub Releases](https://github.com/mizucopo/video-overlap-merger/releases) の Assets から `video-overlap-merger-<バージョン>-linux-x86_64.AppImage` を、書き込み可能なフォルダに `video-overlap-merger.AppImage` として保存します。保存先で実行権限を付けて起動します。FFmpeg と ffprobe は `PATH` から探します。

```sh
chmod +x video-overlap-merger.AppImage
./video-overlap-merger.AppImage
```

以前の Linux 版は gstreamer1.0-plugins-good と gstreamer1.0-libav をインストールし、ZIP を展開して `./video-overlap-merger` を実行します。

### アプリ内更新

起動中のバージョンはメイン画面の右下で確認できます。オフラインでも表示されます。

Linux の AppImage と Apple Silicon の macOS 版では、起動時に新しい安定版を確認します。「更新して再起動」を選ぶと署名を確認して適用します。「あとで」を選ぶと次回起動時に再確認し、「このバージョンはスキップ」を選ぶと次の新版まで通知を止めます。Windows 版とアプリ内更新に未対応の旧版は GitHub Releases から手動で入れ替えてください。

## macOS での開発・起動

Node.js 26（[.node-version](.node-version)）、Rust stable、Xcode Command Line Tools、FFmpeg が必要です。Apple Silicon と Intel の Homebrew の標準パス、および `PATH` から `ffmpeg` と `ffprobe` を探します。

```sh
brew install ffmpeg
npm ci
npm run tauri -- dev
```

ローカルで macOS 用のアプリを作るには `npm run tauri -- build --bundles app` を実行します。開発時の品質チェックは `npm run check` です。

### アプリアイコンの再生成

原本は `src-tauri/icons/app-icon.svg` です。編集後、`npm ci` を済ませたリポジトリのルートで、Tauri のバンドル設定が参照する 6 ファイルを更新します。

```sh
icon_dir=$(mktemp -d)
npm run tauri -- icon src-tauri/icons/app-icon.svg --output "$icon_dir" &&
  cp "$icon_dir/32x32.png" "$icon_dir/128x128.png" "$icon_dir/128x128@2x.png" \
    "$icon_dir/icon.icns" "$icon_dir/icon.ico" "$icon_dir/icon.png" src-tauri/icons/
```

## 使い方

1. 本体・外付け・マウント済み NAS からフォルダを選択します。検索は選択フォルダとそのサブフォルダが対象です。「最短重複時間」は初期値 60 秒で、直接変更できます。短い完全一致も候補になります。
2. 候補を選び、比較プレビューとタイムラインで一致区間を確認します。プレビューは指定位置から最大 30 秒ずつ読み込めます。一致していない候補は「この一致区間を結合に使う」を外します。順序が曖昧なら並べ替えて確定します。
3. タイムラインで区間を選ぶと、映像と音声のソースをそれぞれ指定できます。映像は解像度とビットレートをもとに推奨します。音声の差がある区間は聴き比べ、すべての対象区間で音声を選びます。
4. 基準動画、保存先、ファイル名を確認し、「方式を確認」を実行します。既定の保存先は基準動画のフォルダです。出力は Matroska（`.mkv`）です。再エンコードなしを優先し、一部の H.264 ではつなぎ目だけ再エンコードします。映像・音声の形式や切断位置の組み合わせによって全編の再エンコードが必要な場合は理由を表示して保留します。既存ファイルは上書きしません。
5. macOS では、書き出した結果を再生し、「プレビューを確認した」を押すと元動画を 1 本ずつゴミ箱に移せます。NAS でゴミ箱が使えない場合は、同じ共有内への退避を別途確認します。「退避済み動画」から復元でき、完全削除には専用の確認操作が必要です。

### 書き出しで GPU を使う

起動時に FFmpeg で短いテスト映像を処理し、GPU 支援を利用できるか確認します。利用できる環境では「出力設定」のファイル名の下にある「GPU支援を使う」が初期状態でオンになります。手動で変更した設定は次回も保持されます。確認中や利用できない環境では、保存した設定を残したままチェックを外し、操作を無効にします。

オンにすると、「方式を確認」でつなぎ目だけの再エンコードと判定されたときに、その部分の映像に限って GPU を使います。無劣化コピーを優先し、全編再エンコードが必要な場合は引き続き保留します。検索、プレビュー、音声処理には影響しません。

macOS では VideoToolbox、Windows では NVENC、Linux では NVENC または VA-API に対応した FFmpeg とデバイスが必要です。H.264 のつなぎ目を高画質設定で処理し、映像形式、色設定、フレーム数、時刻を検証します。非対応の場合や GPU での処理・検証に失敗した場合は、同じつなぎ目を CPU で処理します。「書き出し結果」に使用したエンコーダーと、CPU に切り替えた場合はその理由を表示します。中止や保存先のエラーでは再試行しません。

### 検索と書き出しの進捗

画面下部のステータスバーでフォルダ走査、動画解析、重複比較の進み具合を確認できます。見つかった候補は検索中もプレビューできます。結合と元動画の整理は検索完了後に行えます。

「一時停止」で進捗を保存し、「再開」から続けられます。アプリを開き直すと途中経過または前回の完了結果が表示され、検索は手動で開始できます。「中止」を確定すると今回の途中経過を破棄し、前回の完了結果があれば表示に戻ります。「再検索」ではフォルダを確認し、変更されていない解析と比較を再利用します。

検索中に Esc を押すと「一時停止」か「中止」を選べます。書き出し中は Esc から「中止」を選べます。ダイアログを Esc、×、または「キャンセル」で閉じると処理が続きます。書き出しを中止した場合は元動画と既存ファイルを保持します。

検索データは端末内の SQLite に保存します。macOS では `~/Library/Application Support/dev.mizu.video-overlap-merger/`、Windows では `%LOCALAPPDATA%\dev.mizu.video-overlap-merger\`、Linux では `$XDG_DATA_HOME/dev.mizu.video-overlap-merger/`（既定は `~/.local/share/dev.mizu.video-overlap-merger/`）にあります。保存済みの結果や再開に必要なデータを保持しながら、使われなくなったデータを約 1 週間ごとに整理します。

重複検索は映像から候補を推定します。繰り返しや静止画の多い映像では、短い固有場面も比較プレビューで確認してください。各動画の既定の映像・音声トラックを比較と結合に使います。

NAS が上書きなしのファイル移動に対応していない場合、退避・復元時には同じ共有内に動画 1 本分の空き容量が必要です。安全に出力を確定できない共有では、保存先を変更できます。
