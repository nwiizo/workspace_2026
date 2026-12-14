# rust-linux

[go-linux](https://github.com/goccy/go-linux) を参考に、Rust のプロセス内で [unkernel](https://github.com/pithings/unkernel) の Linux を起動してコマンドを実行します。ゲストの CPU は arm64 です。

| 用途 | 入口 | カーネルの実行方法 |
| --- | --- | --- |
| 単一バイナリで Linux を起動し、プロセス、OCI、共有ディレクトリ、ポート、スナップショット、Docker CLI を使う | [rust-linux-native](#wasmtime-なしで-linux-を起動する)（実験版） | ビルド時に Wasm を Rust に変換。Go と Wasmtime は不要 |
| 既存の `Linux` API で Rust 関数や OCI を使う | [rust-linux](#最初のコマンド) | [unkernel-rs](https://github.com/NJannasch/unkernel-rs) と Wasmtime |

ネイティブ版の使い方と [go-linux の機能ごとの対応状況](native/runtime/README.md#go-linux-との対応)を別にまとめています。両パッケージの API とビルド手順は異なります。

## 最初のコマンド

このディレクトリで Rust 1.95 以降を使います。初回はホストがカーネルをダウンロードし、Wasmtime がコンパイルします。デバッグビルドでは数分かかることがあります。通常の起動では [unkernel-rs のキャッシュ](https://github.com/NJannasch/unkernel-rs) を再利用します。

```console
$ rtk proxy cargo run --quiet --example hello
Linux aarch64
hello
```

[実行例](examples/hello.rs)の中心は次の処理です。

```rust
use rust_linux::{Error, Linux};

fn main() -> Result<(), Error> {
    let vm = Linux::new()?;
    let out = vm.command("sh").args(["-c", "uname -sm && echo hello"]).output()?;
    print!("{}", out.stdout_lossy());
    Ok(())
}
```

同じ `Linux` インスタンスではゲストのファイルが次のコマンドにも残ります。`arg` と `args` は文字列をそのまま渡します。パイプや変数展開が必要なときは明示的に `sh -c` を使います。外部から受け取った値はシェルのソースに埋め込まず、引数で渡してください。

`stdin` にはバイト列を渡せます。`output()` は標準出力と標準エラーを別々の `Vec<u8>` に収めて返します。終了コードが 0 以外でも `Ok` です。`exit_code` と `signal` を確認してください。起動やゲストとの通信に失敗すると `Err` を返します。

## Rust の関数をゲストのコマンドにする

[cloaksh](https://github.com/conao3/rust-cloaksh) がホストのクロージャとゲストのパイプを接続します。登録した関数はホストの権限で実行され、ゲストのどのプロセスからも呼べます。引数と入力はゲストが指定できるため、ホストのファイルや認証情報を扱うときは、関数が許す操作を限定してください。

```rust
use rust_linux::{Error, Linux, Program};

fn main() -> Result<(), Error> {
    let upper = Program::new("rust_upper", |ctx| {
        let Ok(input) = ctx.read_stdin_to_string() else { return 1 };
        i32::from(ctx.stdout.write_all(input.to_uppercase().as_bytes()).is_err())
    })?;
    let vm = Linux::with_programs([upper])?;
    let out = vm.command("sh").args(["-c", "printf hello | rust_upper | cat"]).output()?;
    assert_eq!(out.stdout, b"HELLO");
    Ok(())
}
```

## OCI イメージを使う

`Linux::from_image("alpine:3.21")?` はホストからレジストリに接続し、`linux/arm64` のイメージを取得します。実行するコマンドは呼び出し側が指定します。ゲストの外向きネットワークとホストディレクトリの共有は設定していません。ホスト関数の登録と OCI 起動は別の起動方法です。

### カーネルと Alpine を単一バイナリに同梱する

[prepare](examples/prepare.rs) はカーネルと SMP 版の SHA-256 を確認し、OCI レイヤーを適用したルートファイルシステムを tar にまとめます。出力先には未作成のディレクトリを指定します。以下の手順で一度準備すれば、以降のビルドでは最初のコマンドを省けます。

```sh
rtk proxy cargo run --example prepare -- target/embedded alpine:3.21
rtk proxy cargo build --manifest-path standalone/Cargo.toml --target-dir target
rtk proxy ./target/debug/rust-linux-standalone sh -c 'uname -sm && cat /etc/alpine-release'
```

[standalone](standalone/src/main.rs) は `include_bytes!` で `unkernel.wasm` と `rootfs.tar` を埋め込み、実行時はオフラインで起動します。ホストの一時ディレクトリにカーネルを書き出し、ゲスト内で tar を展開して `chroot` します。起動のたびにカーネルをコンパイルするため、複数のコマンドを実行する場合はライブラリで同じインスタンスを使い回すと待ち時間を減らせます。

この方法は小さな信頼できるイメージ向けです。ゲストの既定メモリは 128 MiB で、ファイルの展開にもメモリを使います。OCI の環境変数、作業ディレクトリ、ENTRYPOINT、CMD は tar に含まれません。バイナリや生成したコードを再配布する際は、[unkernel のライセンス](https://github.com/pithings/unkernel/blob/main/LICENSE)、[第三者のソフトウェア](https://github.com/pithings/unkernel/blob/main/THIRD-PARTY.md)、イメージ内の各パッケージの条件を確認してください。

## Wasmtime なしで Linux を起動する

[rust-linux-native](native/runtime/README.md) は独立した Cargo パッケージです。Rust 1.95 以降と、ゲストで動くヘルパーをビルドするための Rust ターゲットを使います。単一 CPU 版のカーネルと BusyBox を含む配布ファイルを `prepare` で取得済みなら、ダウンロードは省略できます。

```sh
rtk proxy rustup target add aarch64-unknown-linux-musl
rtk proxy mkdir -p target/embedded
rtk proxy curl --fail --location --output target/embedded/unkernel.wasm https://cdn.jsdelivr.net/npm/unkernel@0.3.0-261130-3ef745b/dist/unkernel.wasm
rtk proxy cargo build -j 1 --manifest-path native/runtime/Cargo.toml
rtk proxy ./native/runtime/target/debug/rust-linux-native uname -sm
rtk proxy ./native/runtime/target/debug/rust-linux-native run -e MSG=hello alpine:3.21 sh -c 'echo "$MSG"; cat /etc/alpine-release'
```

[ビルド処理](native/runtime/kernel/build.rs) は SHA-256 を照合し、[wasm2rs](https://github.com/hirosassa/wasm2rs) で約 73 MiB の Rust ソースを生成します。初回のコンパイルには多くのメモリと時間が必要です。実行時はカーネルも初期ファイルシステムもバイナリに含まれます。

Rust に組み込むときは、`rust-linux-native` を `native/runtime` へのパス依存に追加します。ゲストのタスク終了時にスレッドのスタックを巻き戻すため、Rust の既定の `panic = "unwind"` を使います。

```toml
[dependencies]
rust-linux-native = { path = "native/runtime" }
```

```rust,ignore
use rust_linux_native::Machine;

let vm = Machine::new()?;
vm.fs().write("/tmp/message", "hello")?;
let out = vm.command("cat").arg("/tmp/message").output()?;
assert!(out.success());
assert_eq!(out.stdout, b"hello");
```

[ホスト](native/runtime/src/host.rs) が時計、乱数、コンソール、初期ファイルシステム、[virtio-vsock](native/runtime/src/vsock.rs) を提供します。ゲストは配布物の `/init` で起動します。[kwtty](native/runtime/src/process.rs) 経由でプロセスごとに入出力を扱えます。Linux のタスクごとに [Rust のスレッド](native/runtime/src/tasks.rs) が呼び出し履歴を保持し、単一 CPU で実行します。

信頼できるコマンドとイメージを検証するための実験版です。ホストの関数、共有ディレクトリ、公開ポートは明示的に設定します。ゲストから外部へのネットワーク接続や JIT には未対応です。

### ABI とバナーだけを確認する

上の `target/embedded` を使います。OCI イメージが不要なら、空の状態から `rtk proxy cargo run --example prepare -- target/embedded` だけで準備できます。[Binaryen](https://github.com/WebAssembly/binaryen) の `wasm-metadce` を PATH に置いてください。[wasm2rs](https://github.com/hirosassa/wasm2rs) は Cargo が取得します。動作確認には Binaryen 134 と wasm2rs 0.7.0 を使いました。

```sh
rtk proxy cargo run --manifest-path native/Cargo.toml
```

[native/build.rs](native/build.rs) は [exports.json](native/exports.json) で指定した `kw_abi_version` と `linux_banner` に必要な処理を残し、Rust ソースを生成します。[検証用の実行ファイル](native/src/main.rs) はメモリを提供して初期化処理を実行し、ABI とバナーを読み取ります。確認した値は `unkernel ABI 4` と `Linux version 7.3.4+` です。

## 検証

通常のテストでは実際に Linux を起動します。Docker Hub を使うテストは個別に実行します。`standalone` には Alpine 同梱ファイル、`native` には配布ファイルと Binaryen、`native/runtime` には配布ファイルを用意します。

```sh
rtk proxy cargo fmt --all --check
rtk proxy cargo clippy --workspace --all-targets --all-features -- -D warnings
rtk proxy cargo test --workspace --all-targets
rtk proxy cargo test --workspace --doc
rtk proxy cargo test --test linux -- --ignored
rtk proxy cargo test --manifest-path standalone/Cargo.toml --target-dir target
rtk proxy cargo test --manifest-path native/Cargo.toml
rtk proxy cargo test -j 1 --manifest-path native/runtime/Cargo.toml --workspace --all-targets
rtk proxy cargo test -j 1 --manifest-path native/runtime/Cargo.toml --workspace --doc
rtk proxy cargo test --manifest-path native/runtime/Cargo.toml --test pull -- --ignored
rtk proxy cargo test --manifest-path native/runtime/Cargo.toml --test engine -- --ignored
```
