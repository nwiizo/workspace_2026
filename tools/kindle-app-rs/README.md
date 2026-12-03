# kindle-capture

Kindle Web ReaderまたはKindle macOSアプリの表示をページ画像として保存し、文字起こしやPDF化を行うRust製CLIです。
[tsunoda-s-ft/kindle-app](https://github.com/tsunoda-s-ft/kindle-app) の公開されている動作を参考に、コードは流用せずRustで組み直しています。

## 実装方針

- `kindle-capture` だけでキャプチャ、PDF生成、トリミング、重複確認を行う
- macOSアプリの操作にはOS標準の `osascript` と `screencapture` を使う
- Web Readerは通常のChromeを利用者が操作してログインし、その既存セッションへChrome DevTools Protocolで接続する
- 通常利用するChromeとは別のプロファイルを使い、Cookieなどのブラウザデータを分離する
- 既存画像の上書き時は以前のキャプチャを `.capture-backup/` へ退避する
- 重複画像は即削除せず、明示的に適用した場合も `.dedupe-trash/` へ移動する

Web Readerでは、利用できる場合は`KindleRenderer` APIを使います。APIが読書位置を返さない場合は、画面上の「次のページ」「前のページ」ボタンでページをめくります。ボタンが見つからない場合は左右キーを試し、本の進行方向を判定します。全冊を取得するときは読書スライダーを優先するので、表紙と本文で「位置」と「ページ」の表示が切り替わる本でも、同じ単位で進捗を記録できます。

## 前提条件

- macOS 14以降
- Rust 1.88以降
- Google Chrome（`web` 使用時）
- Kindle macOSアプリ（`app` 使用時）
- 画面収録とアクセシビリティの許可（`app` 使用時）
- 自分のKindleライブラリで閲覧できる書籍

## ビルド

```console
cargo build --release
./target/release/kindle-capture --help
```

## macOSアプリから取得する

Kindleアプリで対象書籍を開いてから実行します。

```console
kindle-capture app --book "My Book" --max-pages 20
```

ウィンドウ検出が合わない場合は領域を指定できます。

```console
kindle-capture app \
  --book "My Book" \
  --region 120,90,1800,2400 \
  --scale 2.0
```

ページ送り後も同じ画像が続くと、既定では5回で終了します。同一判定の画像は最終出力へ採用しないため、末尾の重複を後処理する必要は通常ありません。
描画の揺れで同一判定が働かない場合に備え、`--max-pages` 未指定時も2000ページで停止します。

## Web Readerから取得する

初回実行では専用プロファイルの通常のChromeが開きます。その画面でKindleへログインし、ログイン側の確認画面が出た場合もブラウザ上で完了してください。ツールはログイン操作を自動化せず、取得時に新しいReaderタブを1枚開いて待機します。Reader内の「前回読んでいたページ」確認は現在位置を維持する側で閉じます。次回以降は同じプロファイルとデバッグポートを再利用します。

```console
kindle-capture web --asin B0DSKPTJM5
```

Chromeの起動には`--remote-debugging-port`と`--user-data-dir`だけを使い、`--enable-automation`などの自動操作用フラグは付けません。既定のデバッグポートは`9445`です。ほかの用途と重なる場合は変更できます。

```console
kindle-capture web --asin B0DSKPTJM5 --debug-port 9555
```

キャプチャが終わってもChromeは閉じません。次の書籍でも同じウィンドウを使えます。

Readerタブはバックグラウンドで開きます。ページ送りと画像取得はそのタブ宛てに実行するため、キャプチャ中も別のタブやアプリに入力を続けられます。初回ログインが必要なときは、専用ChromeのReaderタブを選んでください。

`--start` を省略すると、先頭まで戻してから取得します。非公開APIを使えない本では、ページ送りを3回試しても読書位置が変わらなければ取得を終了します。

既定のプロファイルは次の場所です。

```text
~/Library/Application Support/kindle-app-rs/chrome-profile
```

Chrome 136以降は通常のChromeデータディレクトリに対するリモートデバッグが制限されています。そのため、このツールは `~/Library/Application Support/Google/Chrome` の指定を拒否します。背景は[Chrome公式の案内](https://developer.chrome.com/blog/remote-debugging-port)を参照してください。

部分取得やページ上限も指定できます。

`--start` または `--end` を指定すると、Readerの位置番号を優先します。ページ番号だけが表示される本では、読書スライダーの先頭を1とした位置を使います。この値は紙の本のページ番号とは異なります。書籍全体の位置の範囲は `metadata.json` の `position_range` で確認できます。

```console
kindle-capture web \
  --asin B0DSKPTJM5 \
  --start 500 \
  --end 10000 \
  --max-pages 20
```

## Web Readerの本文を文字に起こす

Readerが本文を画像で表示する本は、キャプチャした画像にローカルのTesseractでOCRをかけます。縦書きの日本語では `tesseract --list-langs` に `jpn_vert` があることを確認してください。モデルを別のディレクトリに置いた場合は `--tessdata-dir` で指定できます。

```console
kindle-capture web --asin B09BDX249Y
kindle-capture transcribe --input ./kindle-captures/B09BDX249Y --output book.md
```

ヘッダーやページ送りボタンも映っている場合は、保存したPNGで本文領域を確認し、`--crop 左,上,右,下` をピクセル単位で指定します。横書きには `--lang jpn --psm 6`、英語には `--lang eng --psm 6` を使えます。

Markdownの見出しは元画像のファイル名です。表紙、図版、ルビ、縦横が混在する箇所は誤認識しやすいため、該当画像と照合できます。OCRをやり直す場合は保存済み画像から `transcribe` だけを実行できます。

## PDF生成

```console
kindle-capture pdf --input ./kindle-captures/B0DSKPTJM5
```

既定の `--resize 1.0` では、PNGの画素数・色・透明度を保ってPDFに保存します。リサイズ時だけ `--quality` で指定した品質のJPEGに変換します。PDF生成には `lopdf` を使い、各ページの画像を圧縮してから次のページを読み込みます。

```console
kindle-capture pdf \
  --input ./kindle-captures/B0DSKPTJM5 \
  --output my-book.pdf \
  --resize 0.7 \
  --quality 80
```

既存PDFを置き換える場合は `--overwrite` が必要です。

## トリミング

元画像を残したまま、既定では入力ディレクトリ内の `trimmed/` へ出力します。

```console
kindle-capture trim \
  --input ./kindle-captures/MyBook \
  --crop 100,50,1700,2300
```

特定ページだけ処理する場合:

```console
kindle-capture trim \
  --input ./kindle-captures/MyBook \
  --crop 100,50,1700,2300 \
  --pages 5,8,10
```

出力先が空でなければ停止します。既存のトリミング結果を消して続行する動作はありません。

## 末尾の重複確認

既定は確認だけで、ファイルを移動しません。

```console
kindle-capture dedupe-tail --input ./kindle-captures/MyBook
```

結果を反映する場合:

```console
kindle-capture dedupe-tail \
  --input ./kindle-captures/MyBook \
  --apply
```

対象画像は `<input>/.dedupe-trash/` へ移動するため、必要なら戻せます。

## 設定

`config.yaml` は元ツールと同じトップレベル構成です。指定がない項目には既定値を使います。

```console
kindle-capture --config ./config.yaml web --asin B0DSKPTJM5
```

キャプチャ結果は従来どおり `page_0001.png`、`page_0002.png`、`metadata.json` の構成です。Webキャプチャの `metadata.json` も元ツールの項目名を維持しています。

## 検証

```console
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all --all-targets
```

自動テストでは、入力検証、設定の既定値、画像類似判定、トリミング、復元可能な重複処理、PDFページ数、CLIの終了コードを確認します。Kindleへのログイン、画面収録許可、購入済み書籍が必要な往復操作は手動確認が必要です。

元リポジトリにある書名のオンライン取得、AI向けSkill、切り抜き位置のマーカー画像生成は初版に含めていません。表紙だけ必要な場合は `app --max-pages 1` で1ページ取得できます。

## 注意事項

このツールは私的利用を想定しています。著作権、AmazonおよびKindleの利用条件を守り、生成した画像やPDFを再配布しないでください。固定レイアウト書籍やコミックには対応していません。
