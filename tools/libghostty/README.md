# Rust から libghostty-vt を使う

`libghostty-vt` は、文字や端末制御シーケンスを受け取り、画面に並ぶ文字とカーソルの位置を更新するライブラリです。このサンプルでは、Rust からメモリ上の端末に進捗メッセージを書き、同じ行を更新してから画面を読み出します。

## 実行

macOS で Rust 1.96 以降と Xcode Command Line Tools を用意し、このディレクトリで実行します。

```sh
cargo run --quiet
```

```text
Hello from Rust!
Ready
```

Rust 側には `ghostty-vt` 0.9.0 を使います。macOS では初回ビルド時に依存 crate が Ghostty 公式のビルド済みライブラリ（libghostty-vt 1.0.1）をダウンロードして静的リンクします。初回はネットワーク接続が必要です。[Rust バインディング](https://docs.rs/ghostty-vt/0.9.0+ghostty-vt.1.0.1/ghostty_vt/)

## コードの読み方

1. `Terminal::new` で 32 列 × 2 行の端末を作ります。
2. 最初の `vt_write` で 1 行目に `Hello from Rust!`、2 行目に `Downloading...` を書きます。次の `vt_write` で `\r` がカーソルを行頭へ戻し、`\x1b[K` がそこから行末までを消去します。ここで `Ready` を書くと、元の長い文字列の末尾も消えた状態になります。
3. `Formatter` で端末の画面をプレーンテキストとして標準出力へ書き出します。`cargo test` はこの出力が上の 2 行と一致することを確認します。

制御シーケンスの効果を試すには、2 回目の入力から `\x1b[K` だけを外して再実行します。行頭の 5 文字だけが上書きされ、2 行目は `Readyoading...` になります。[サンプルのソース](src/main.rs)

発表のように対話型の GUI 端末へ組み込む場合は、シェルを疑似端末（PTY）で起動し、PTY から読んだバイト列を同じ `vt_write` に渡します。GUI 側は端末の画面状態から文字や色を描画し、キー入力を PTY へ返します。[発表資料](https://speakerdeck.com/tokujiros/libghostty-vt-tozi-zuo-gui-raiburaride-meng-nozi-zuo-taminarusheng-huo)
