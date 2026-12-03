# Rust から libghostty-vt を使う

`cargo run` で「libghostty-vt」という独立したウィンドウが開きます。Rust が疑似端末（PTY）を介してシェルと通信し、`libghostty-vt` が更新した文字・色・カーソルを描画します。

## 実行

macOS で Rust 1.96 以降と Xcode Command Line Tools を用意し、このディレクトリで実行します。

```sh
cargo run --quiet
```

ウィンドウにプロンプトが出たら、`pwd` と入力して Return を押してください。`sleep 30` は Ctrl-C で中断でき、`exit` でウィンドウが閉じます。起動するシェルは環境変数 `SHELL` で選び、未設定なら `/bin/sh` を使います。

GUI には eframe を使っています。ウィンドウで受け取ったキー入力を PTY に送り、シェルから返るバイト列を `Terminal::vt_write` に渡します。`RenderState` から各セルの文字と色を取り出して描画し、ウィンドウの大きさに合わせて画面と PTY の行数・列数を更新します。スクロール履歴とマウス操作は対象外です。[ウィンドウの実装](src/window.rs)

今使っているターミナル内で起動するには `cargo run --quiet -- --tty` を使います。こちらはモノクロ表示です。[端末内での実装](src/shell.rs)

通常のテストは `cargo test` で実行できます。デスクトップで `cargo test --test window -- --ignored` を実行すると、標準入力を閉じた状態からウィンドウを開き、PTY 上のシェルの終了コードが返るところまで検証します。

Rust 側には `ghostty-vt` 0.9.0 を使います。macOS では初回ビルド時に依存 crate が Ghostty 公式のビルド済みライブラリ（libghostty-vt 1.0.1）をダウンロードして静的リンクします。初回はネットワーク接続が必要です。[Rust バインディング](https://docs.rs/ghostty-vt/0.9.0+ghostty-vt.1.0.1/ghostty_vt/)

## 制御シーケンスのデモ

固定のバイト列で行の上書きを試すには、次のコマンドを実行します。

```sh
cargo run --quiet -- --demo
```

```text
Hello from Rust!
Ready
```

1. `Terminal::new` で 32 列 × 2 行の端末を作ります。
2. 最初の `vt_write` で 1 行目に `Hello from Rust!`、2 行目に `Downloading...` を書きます。次の `vt_write` で `\r` がカーソルを行頭へ戻し、`\x1b[K` がそこから行末までを消去します。ここで `Ready` を書くと、元の長い文字列の末尾も消えた状態になります。
3. `Formatter` で端末の画面をプレーンテキストとして標準出力へ書き出します。`cargo test` はこの出力が上の 2 行と一致することを確認します。

制御シーケンスの効果を試すには、2 回目の入力から `\x1b[K` だけを外して再実行します。行頭の 5 文字だけが上書きされ、2 行目は `Readyoading...` になります。[サンプルのソース](src/main.rs)

発表のように対話型の GUI 端末へ組み込む場合は、シェルを疑似端末（PTY）で起動し、PTY から読んだバイト列を同じ `vt_write` に渡します。GUI 側は端末の画面状態から文字や色を描画し、キー入力を PTY へ返します。[発表資料](https://speakerdeck.com/tokujiros/libghostty-vt-tozi-zuo-gui-raiburaride-meng-nozi-zuo-taminarusheng-huo)
