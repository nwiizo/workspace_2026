# ISUCON2026 再挑戦の最終構成

ISUReal を Rust と PostgreSQL 18 で動かした延長戦の記録。2026年11月11日 12:42 JST に終了し、12:49 に競技環境を削除した。ここには削除直前のアプリとホスト設定を収録している。[元リポジトリの終了記録](https://github.com/nwiizo/isucon2026-rematch/blob/92187120f00d2ee4cfb3cae7058417e6f40c2c84/runs/isucon-main-handoff.md)

| 記録 | 実験・ジョブ | 得点 |
| --- | --- | ---: |
| 延長戦の最高 | E899 · #53793 | 551,427 |
| 最後の走行 | E1029 · #54063 | 536,999（PASS） |

最後の走行では、asia1 で画像のエクスポートが混み合ったときに asia2 のディスクも使った（P2D）。アジアで増えた得点を欧米での減少が相殺したため、走行後の E1030 で asia1 の設定を取り下げた。削除直前のバイナリは `ec655b85` のまま。536,999 点は設定を取り下げる前の記録に当たる。[設定の差分](https://github.com/nwiizo/isucon2026-rematch/commit/19222a93)

## ファイルの見方

収録元は [main の終了時点のコミット](https://github.com/nwiizo/isucon2026-rematch/tree/92187120f00d2ee4cfb3cae7058417e6f40c2c84)。次のディレクトリは同コミットの内容と配置を保っている。

| パス | 内容 |
| --- | --- |
| [webapp/rust/](webapp/rust/) | Rust アプリ、テスト、依存関係のロックファイル。ソースは稼働バイナリのコミットと同一。 |
| [webapp/sql/](webapp/sql/) · [webapp/public/](webapp/public/) | DB のスキーマ・初期化 SQL とブラウザに配信する静的ファイル。 |
| [hosts/isucon1/](hosts/isucon1/) | asia1。アジアのアプリと書き込みを担当。P2D の撤回箇所は [systemd の override.conf](hosts/isucon1/etc/systemd/system/isureal-rust.service.d/override.conf) に残る。 |
| [hosts/isucon2/](hosts/isucon2/) · [hosts/isucon3/](hosts/isucon3/) | 欧州・米州の受け口。地域内の読み取りや画像配信を担い、asia1 への往復を減らした。 |
| [hosts/isucon4/](hosts/isucon4/) · [hosts/common/](hosts/common/) | asia2 の PostgreSQL 18 と画像ストレージ、およびホスト共通の設定。 |

`hosts/` には旧構成や切り替え用の設定も含まれる。どの変更が得点に効いたかは、元リポジトリの[実験の経緯](https://github.com/nwiizo/isucon2026-rematch/blob/92187120f00d2ee4cfb3cae7058417e6f40c2c84/docs/history.md)で追える。

## ローカルでの確認

`webapp/rust/` で、同梱の Rust 1.99.1 とロックファイルを使う。

```sh
rtk proxy cargo test --locked --workspace --all-targets
```

専用の PostgreSQL や競技データを使うテストには個別に `#[ignore]` と実行条件が付いている。競技ベンチの再現には、主催者のルーター、初期データ、各ホストの環境ファイルを別途用意する必要がある。
