# rust-linux-native

Rust のテストや CLI の中で linux/arm64 のゲストを起動します。Go、Wasmtime、Docker デーモンは不要です。[ビルド手順](../../README.md#wasmtime-なしで-linux-を起動する)はプロジェクトのルートから実行してください。このページのコマンドは `native/runtime` から実行します。

## Rust のテストでゲストを使う

[std::process::Command](https://doc.rust-lang.org/std/process/struct.Command.html) と [Child](https://doc.rust-lang.org/std/process/struct.Child.html) に合わせて、引数をそのまま渡す操作と、起動したプロセスを待つ操作を分けています。`Command::new` は実行ごとに新規起動します。`vm.command` は同じカーネルやファイルを使い続けます。`Machine::clone` は同じゲストを共有します。最後のハンドルを破棄するとゲストが停止します。

```rust
use rust_linux_native::Machine;
use std::{io::Write, time::Duration};

let vm = Machine::new()?;
vm.fs().write("/tmp/message", "hello")?;
let mut child = vm.command("sh")
    .args(["-c", "echo ready; cat /tmp/message; cat"])
    .timeout(Duration::from_secs(20))
    .spawn()?;
child.stdout.as_mut().expect("stdout")
    .wait_for("ready", Duration::from_secs(5))?;
child.stdin.take().expect("stdin").write_all(b"!")?;
let output = child.wait_with_output()?;
assert!(output.success());
assert_eq!(output.stdout, b"ready\nhello!");
# Ok::<(), rust_linux_native::Error>(())
```

`stdin` は [Write](https://doc.rust-lang.org/std/io/trait.Write.html)、`stdout` と `stderr` は [Read](https://doc.rust-lang.org/std/io/trait.Read.html) です。入力ハンドルを破棄すると EOF を送ります。終了コードが非ゼロでも `Ok` になるため、`success()`、`exit_code`、`signal` を確認してください。タイムアウトや出力量の超過は `Error::Timeout`、`Error::OutputLimit` で区別できます。

[testcontainers-rs の起動待ち](https://docs.rs/testcontainers/latest/testcontainers/core/enum.WaitFor.html)を参考に、準備が完了したことを確認して次の処理に進めます。`ChildOutput::wait_for` は未読の出力を残し、複数回に分かれたバイト列も検出します。TCP は `wait_for_tcp`、イメージの HEALTHCHECK は `wait_healthy` で待てます。

```rust
use rust_linux_native::Machine;
use std::time::Duration;

let vm = Machine::new()?;
let mut server = vm.command("nc")
    .args(["-lk", "-p", "8200", "-e", "/bin/cat"]).spawn()?;
vm.wait_for_tcp(8200, Duration::from_secs(10))?;
let published = vm.publish_tcp("127.0.0.1:0", 8200)?;
let address = published.local_addr();
assert_ne!(address.port(), 0);
drop(published);
server.kill()?;
server.wait()?;
# Ok::<(), rust_linux_native::Error>(())
```

ホストのポートを使わずに接続する場合は `vm.dial_tcp(8200, timeout)` を使います。`PublishedPort` を破棄するとリスナーと中継中の接続を閉じます。外部プロセスから接続する必要がある場合だけポートを公開してください。

## Rust の関数をゲストから呼ぶ

```rust
use rust_linux_native::{Config, Machine, Program};
use std::io::{Read, Write};

let upper = Program::new("rust_upper", |process| {
    let mut input = String::new();
    process.stdin().take(4096).read_to_string(&mut input)?;
    process.stdout().write_all(input.to_uppercase().as_bytes())?;
    Ok(0)
})?;
let vm = Machine::boot(Config { programs: vec![upper], ..Config::default() })?;
let out = vm.exec("sh", ["-c", "printf hello | rust_upper | cat"])?;
assert_eq!(out.stdout, b"HELLO");
# Ok::<(), rust_linux_native::Error>(())
```

登録したコマンドは `/usr/bin` に置きます。関数はホストの権限で動きます。ゲスト内のすべてのプロセスが呼び出せるため、引数、PID、環境変数などを信頼しないでください。`Process::read` と `write` は呼び出したゲストプロセスの権限と作業ディレクトリを使います。ファイル転送はパス込みで 1 MiB までです。ホストの関数内で長時間ブロックする処理は、ゲスト側のタイムアウトでは中断できません。

## 同じ初期状態からテストを分ける

```rust
use rust_linux_native::{Machine, Snapshot};
let vm = Machine::new()?;
vm.fs().write("/tmp/key", "original")?;
let snapshot = vm.snapshot()?;
let mut bytes = Vec::new();
snapshot.write_to(&mut bytes)?;
let a = Snapshot::read_from(&bytes[..])?.restore()?;
let b = snapshot.restore()?;
a.fs().write("/tmp/key", "changed")?;
assert_eq!(b.fs().read("/tmp/key")?, b"original");
# Ok::<(), rust_linux_native::Error>(())
```

スナップショットには使用中のメモリ、単調時計、コマンドの既定値と環境変数、イメージの設定が含まれます。ゲストの機密情報が入るため、Git の外で保管してください。SHA-256 は破損検出用です。信頼できる作成元の同じ形式・カーネルのデータだけを復元してください。Rust の関数は保存されません。`restore_with` で同名の関数を再登録できます。ホストとの接続や進行中の I/O を復元する用途には使えません。

## CLI とイメージ

```sh
rtk proxy ./target/debug/rust-linux-native --help
rtk proxy ./target/debug/rust-linux-native uname -sm
rtk proxy ./target/debug/rust-linux-native run -e MESSAGE=hello -w /tmp - sh -c 'echo "$MESSAGE $PWD"'
rtk proxy ./target/debug/rust-linux-native pull alpine:3.21
rtk proxy ./target/debug/rust-linux-native images
rtk proxy ./target/debug/rust-linux-native save -o target/alpine.img alpine:3.21
rtk proxy ./target/debug/rust-linux-native run -u 123:456 target/alpine.img id
rtk proxy ./target/debug/rust-linux-native run -v "$PWD/tests:/example:ro" alpine:3.21 ls /example
rtk proxy ./target/debug/rust-linux-native rmi alpine:3.21
```

- `run` にはイメージ名、キャッシュ ID、Docker save の tar、OCI レイアウトのディレクトリか tar、保存したイメージ、または内蔵 BusyBox を表す `-` を渡します。指定した引数が CMD を置き換えます。`--entrypoint` は実行プログラムを置き換えます。`run` は標準入力を転送し、標準出力と標準エラーを順次返します。通常の引数は UTF-8、入出力はバイト列です。
- キャッシュ先は `RUST_LINUX_CACHE`、未指定なら `$HOME/.cache/rust-linux/images` です。`pull` は再取得し、`run` はキャッシュを優先します。`save` は既存ファイルを上書きしません。出力はこのパッケージ固有の形式です。
- `-v HOST:GUEST` と `Mount::new(host, guest)` は読み取り専用です。`:rw` または `.writable()` を指定するとゲストの変更がホストに反映されます。通常ファイルを置いた専用ディレクトリだけを共有してください。ホストでは [cap-std の Dir](https://docs.rs/cap-std/latest/cap_std/fs/struct.Dir.html) を介して開いたディレクトリを基準に操作します。
- 既定の RAM は 128 MiB です。`-m` は MiB 単位、`Config::memory_bytes` は 32〜1024 MiB の範囲で 64 KiB の倍数です。イメージの展開も RAM を使います。レイヤーの処理上限は合計 256 MiB です。出力の上限はプロセスごとに標準出力と標準エラーの合計で 16 MiB です。`--max-output` と `Config::max_output_bytes` で変更できます。読みながら使う場合も上限が適用されます。
- `Command::new` の実行期限は 90 秒です。`Machine` と `run` は既定でコマンドの実行期限を設けません。`--timeout` は秒単位です。起動待ちは既定 60 秒で、イメージの取得と展開は別です。強制停止にはゲストがホストに制御を返す必要があります。

### コンパイル時にイメージを埋め込む

上の `save` を実行してから、同じパッケージの Rust コードで次のように読み込みます。実行時のキャッシュやレジストリは不要です。

```rust,ignore
use rust_linux_native::{Config, Image, Machine};
let bytes = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/target/alpine.img"));
let image = Image::read(&bytes[..])?;
let vm = Machine::boot(Config { image: Some(image), ..Config::default() })?;
assert!(vm.exec("cat", ["/etc/alpine-release"])?.success());
# Ok::<(), rust_linux_native::Error>(())
```

`target/alpine.img` があれば `rtk proxy cargo test --workspace --doc -- --ignored` でこの例を実行できます。

## Docker CLI から操作する

Unix ソケットだけで受け付けます。ソケットを操作できるプロセスはイメージを取得し、ホストのリソースを使ってゲストを起動できます。専用の非公開ディレクトリを用意してください。以下では 2 つの端末で同じパスを指定します。

```sh
rtk proxy mkdir -m 700 "$HOME/.rust-linux-test"
rtk proxy ./target/debug/rust-linux-native dockerd -H "unix://$HOME/.rust-linux-test/docker.sock"
```

```sh
rtk proxy docker -H "unix://$HOME/.rust-linux-test/docker.sock" run --rm alpine:3.21 cat /etc/alpine-release
rtk proxy docker -H "unix://$HOME/.rust-linux-test/docker.sock" run -d --name demo alpine:3.21 sh -c 'echo ready; exec sleep 120'
rtk proxy docker -H "unix://$HOME/.rust-linux-test/docker.sock" exec demo uname -m
rtk proxy docker -H "unix://$HOME/.rust-linux-test/docker.sock" logs demo
rtk proxy docker -H "unix://$HOME/.rust-linux-test/docker.sock" stop demo
rtk proxy docker -H "unix://$HOME/.rust-linux-test/docker.sock" rm demo
```

ライブラリでは `Engine::listen(socket_path, image_store)` の戻り値を保持している間、API を提供します。コンテナの状態とログはプロセス内に保持します。終了すると失われます。

## go-linux との対応

比較対象は [goccy/go-linux の 702a9cc](https://github.com/goccy/go-linux/tree/702a9ccccbb3ee68b32e68e7afad54574824bf37) です。ネイティブ版の確認範囲を示します。ホストは macOS arm64 で検証しました。信頼できるゲストを使う実験向けです。

| 機能 | 確認した動作 | 未対応・制限 |
| --- | --- | --- |
| [起動とプロセス](tests/session.rs) | 同じゲストで複数回実行、環境変数、作業場所、パイプ、終了状態、シグナル、端末リサイズ、出力上限、期限、ASLR | 単一 CPU。ゲストの JIT は未実装。ホストの端末サイズ変更の自動転送は未対応 |
| [ファイル](tests/files.rs) | 読み書き、一覧、stat、リンク、rename、chmod、時刻設定、tar の入出力 | UTF-8 パスに限定。ランダムアクセス可能なファイルハンドルは未対応 |
| [マウント](tests/mount.rs) | ホストディレクトリの 9P 共有、読み取り専用・読み書き、作成・更新・改名・削除 | 任意の仮想 FS、共有先のリンク作成、所有者・モード・時刻の変更などは未対応 |
| [Rust 関数](tests/program.rs) | 引数・環境・作業場所、標準入出力、ゲスト内ファイル、同時起動上限 | 呼び出し元プロセスによる子プロセス生成やソケット操作などは未対応 |
| [通信](tests/network.rs) | ゲストのループバック TCP 接続、ホストへの TCP 公開、起動待ち | UDP、Unix ソケット転送、外向き通信と許可規則、マシン間ネットワーク、名前解決は未対応 |
| [イメージ](tests/image.rs)・[アーカイブとキャッシュ](tests/archives.rs) | linux/arm64、[Docker Hub](tests/pull.rs)、匿名 HTTPS、非圧縮・gzip、whiteout、CMD、ENTRYPOINT、環境、ユーザー、作業場所、ヘルスチェック、独自形式の保存と読み込み | 非公開レジストリ認証、zstd、EROFS、go-linux の保存形式との互換性、VOLUME の自動処理などは未対応。ゲスト内で tar を展開して chroot |
| [スナップショット](tests/snapshot.rs) | RAM の保存と復元、待機中のプロセスの PID、複数の独立した復元、イメージの既定値 | マウント中は保存を拒否。ホスト接続・実行中のコールバックや任意のプロセス状態の完全な復元は未保証 |
| [CLI](tests/boot.rs) | コマンド実行、run、console、pull、images、save、rmi、version、dockerd | console はゲストのシェルを PTY で開く。カーネルコンソールへの直接接続、端末の raw モードは未対応 |
| [Docker Engine API](tests/engine.rs) | Unix ソケットでのイメージ取得と一覧・詳細、コンテナ作成・起動・出力接続・待機・一覧・詳細、logs、exec、docker cp のファイル往復、停止、削除 | [API v1.47](https://docs.docker.com/reference/api/engine/version/v1.47/) の一部。対話入力、ログの追尾、名前付きネットワーク、TCP 待受や Compose 全体には未対応。未実装のオプションを無視する場合あり。docker cp の tar は 16 MiB まで |

## 検証

```sh
rtk proxy cargo fmt --all --check
rtk proxy cargo clippy --workspace --all-targets --all-features -- -D warnings
rtk proxy cargo test --workspace --all-targets
rtk proxy cargo test --workspace --doc
rtk proxy rustfmt --edition 2024 --check guest/main.rs
```

通常テストは外部レジストリや Docker CLI を必要としません。公開イメージの取得を含むテストは `rtk proxy cargo test --test pull -- --ignored`、Docker CLI を専用ソケット・一時設定で実行するテストは `rtk proxy cargo test --test engine -- --ignored` です。
