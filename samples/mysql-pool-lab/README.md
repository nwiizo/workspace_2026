# Rust で MySQL の接続が作り直される条件を調べる

MySQL が返す `CONNECTION_ID()` と、接続を借りるまでの時間、SQL の応答時間を記録する。通常の試験は MySQL だけで動く。途中で通信を切る試験は [オプション](#通信切断を試す場合のみ) に分けた。[実測結果と読み方](results.md)に、接続の破棄、外部からの切断、プールの空き待ちを見分ける手順をまとめた。

| 試験 | [Rust のテスト](tests/pool.rs) |
| --- | --- |
| 16 本借りてまとめて返す操作を 100 回繰り返す | `async_idle_limit`, `sqlx_bursts`, `sync_bursts` |
| SQLx の `idle_timeout` を 55 秒と 20 秒にして 62 秒後に借りる | `minute`（直結）、`proxy_minute`（任意） |
| 4 本から 1 本へ需要が落ちた後に、再び 4 本借りる | `partial_idle`（任意） |
| 3 秒の切断後に生存確認の有無を調べる | `sqlx_unchecked`, `sync_session_and_idle`（任意） |
| 1 本しかない接続を借りたまま次の取得を試す | `sqlx_wait` |
| 同じ接続が空くのを待った時間と SQL の実行時間を分ける | [successful_checkout](tests/queue/mod.rs) |
| 同じ物理接続でセッション変数が残るか確かめる | `session_state`, `sync_session_and_idle`（後者のみ任意） |

更新中にタイムアウトした場合の再送、未完了のトランザクション、ロック待ち、取得キャンセルも [Rust の追加試験と Grafana の再現手順](failures.md) で扱う。スクリーンショットは [接続の再作成](evidence/bursts.png)、[プールとログ](evidence/pool-metrics.png)、[自動コミット](evidence/trace-autocommit.png)、[トランザクション](evidence/trace-transaction.png)、[同じ依頼を 2 回処理した結果](evidence/duplicates.png) の 5 枚。

依頼の重複、外部キー、列の入れ替え、インデックスと分離レベルによる接続待ちは [DB 設計の試験](design.md) を参照。直結の 18 件には設計の Rust テスト 5 件を含む。列順を変える SQL もテストで実行し、実際に加算された行を確かめる。

## 起動

Rust と Cargo、Docker Compose v2 以降、OpenSSL を使う。以下はこのディレクトリから同じシェルで実行する。`rtk` がない場合は `rtk proxy` を外す。Colima ではホストから設定ファイルをマウントできる場所に置く。

[Compose](compose.yaml) は検証専用の MySQL を tmpfs に作る。実データは使わない。一般クエリログを有効にするため、実サービスのクエリや認証情報を持ち込まない。ポートはすべてホストのループバックに限定し、実行ごとに自動割り当てする。

```sh
export POOL_PASSWORD="$(rtk proxy openssl rand -hex 20)"
rtk proxy docker compose config -q
rtk proxy docker compose up -d db
rtk proxy docker compose exec -T db sh -c 'MYSQL_PWD="$MYSQL_PASSWORD" mysql -h 127.0.0.1 -u "$MYSQL_USER" -BN -e "SELECT VERSION(), @@session.wait_timeout, @@global.max_connections"'
```

起動直後に接続できなければ最後のコマンドを再実行し、タイムアウトと接続上限がいずれも 60 と表示されるのを待つ。`POOL_PASSWORD` はこの実験だけの一時パスワード。`DB_PORT` は MySQL 直結のポート。

```sh
export DB_PORT="$(rtk proxy docker compose port db 3306 | rtk proxy cut -d: -f2)"
```

## 計測

まず直結で比較する。次のコマンドの前後で、下の「ログとメトリクス」にある件数を取る。時間の比較には release ビルドを使う。

```sh
rtk proxy cargo test --release --test pool -- --ignored --nocapture --test-threads=1 async_idle_limit sqlx_bursts sync_bursts
```

直結の時間比較だけを実行するには次の 1 行目を使う。`--exact` を外すと `proxy_minute` も選ばれる。2 行目は直結の全 18 件で、1 行目の試験も含む。Grafana に送る試験は [別の手順](failures.md) で実行する。

```sh
rtk proxy cargo test --release --test pool -- --ignored --nocapture --exact minute
rtk proxy cargo test --release --test pool -- --ignored --nocapture --test-threads=1 --skip proxy_ --skip partial_idle --skip sqlx_unchecked --skip sync_session_and_idle
```

`tracing` は `minute` の SQLx リクエストで `acquire` と `query` を子スパンとして出す。計測対象は接続取得と ID 照会までで、返却時の通信は含まない。別プロセスの時計にずれがあるので、時間差は同一プロセス内で計算する。

## ログとメトリクス

```sh
rtk proxy docker compose exec -T db sh -c 'MYSQL_PWD="$MYSQL_PASSWORD" mysql -u "$MYSQL_USER" --batch -e "SHOW GLOBAL STATUS"' | rtk proxy grep -E '^(Connections|Threads_connected|Aborted_clients|Aborted_connects|Max_used_connections)[[:space:]]'
rtk proxy docker compose exec -T db grep -c 'Connect.*pool_lab@.*on pool_lab using TCP/IP' /tmp/pool.log
rtk proxy docker compose exec -T db grep -c 'Query.*SELECT CAST(CONNECTION_ID() AS UNSIGNED)' /tmp/pool.log
```

MySQL の `Connections` には観測用の接続も含まれる。検証ユーザーの TCP 接続に絞った一般クエリログの件数と照合する。ログで個別の ID を追うには、次の `49` を実際の ID に置き換える。

```sh
rtk proxy docker compose exec -T db grep -E '[[:space:]]49 (Connect|Query|Quit)' /tmp/pool.log
```

## 通信切断を試す場合のみ

実行中の更新で応答が届かなくなる事例や、外部からのアイドル切断を試す場合に限り、次の 5 件を追加する。`PROXY_PORT` と `MINUTE_PORT` は [HAProxy](haproxy.cfg) の 3 秒と 60 秒の経路を指す。

```sh
rtk proxy docker compose up -d proxy
rtk proxy docker compose exec -T proxy haproxy -c -f /usr/local/etc/haproxy/haproxy.cfg
export PROXY_PORT="$(rtk proxy docker compose port proxy 3306 | rtk proxy cut -d: -f2)"
export MINUTE_PORT="$(rtk proxy docker compose port proxy 3307 | rtk proxy cut -d: -f2)"
rtk proxy cargo test --release --test pool -- --ignored --nocapture --test-threads=1 proxy_ partial_idle sqlx_unchecked sync_session_and_idle
rtk proxy docker compose logs --no-color proxy
```

## コードの検査と終了

```sh
rtk proxy cargo fmt --all --check
rtk proxy cargo clippy --workspace --all-targets --all-features -- -D warnings
rtk proxy cargo test --workspace --all-targets
rtk proxy docker compose --profile telemetry down -v
unset POOL_PASSWORD DB_PORT PROXY_PORT MINUTE_PORT POOL_OTLP_PORT GF_URL
```

DB と一般クエリログはコンテナの削除時に消える。
