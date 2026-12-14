# Rust の処理がタイムアウトしたあとに MySQL で何が起きたか

2026-12-13、hdymac に専用の MySQL 8.4.13 を起動した。SQLx 0.9.1、mysql_async 0.37.1、InnoDB、TCP 直結を使用。外部からの切断を再現する 1 件だけ HAProxy 3.2.28 を通した。既存の [アイドル切断の試験](results.md) とは別に、接続の取得中と SQL の実行中に待つのをやめた場合を調べた。

更新テストの Rust 側の待ち時間には、進行不能時にテストを止める 7 秒の上限もある。1205 の試験はプール外の専用接続を使い、試験後に接続ごと閉じる。クライアントと Colima は同じ Mac 上で、TLS は使わず MySQL の一般クエリログを有効にした。

## 7 件の追加試験

[取得テスト](tests/failures/mod.rs)と[更新テスト](tests/failures/writes.rs)に再現条件と期待値がある。元の 6 件に 12 月 14 日の検証を追加した。実行ごとに接続 ID は変わる。

| テスト | 操作 | 実測 |
| --- | --- | --- |
| `cancelling_acquire_before_and_after_checkout` | プール上限 1 本。取得の Future を 150 ms でキャンセル | 6102 を使用中の空き待ちなら size 1、idle 0。返却後に `before_acquire` を意図的に止めると size 0。次は 6103 |
| `cancelled_update` | ロック中の UPDATE を待つのをやめて接続を返し、ロック解除後に同じ加算を明示的に再送 | 自動コミットは 6105 で 0 → 1 → 2。未完了の Transaction を破棄した場合は 6107 で 0 → 0 → 1。両方とも解除前の取得は 150 ms で期限切れ |
| `mysql_async_cancelled_update` | 自動コミットの UPDATE を待つのをやめる | 6114 → 6115。`discarded_unestablished_connection` は 1。別接続から読むと 1 |
| `manual_transaction_crosses_checkout_boundary` | 生の START TRANSACTION で加算し、コミットせず返す | 同じ 6112 を借り直すと 1、外からは 0。明示的に ROLLBACK 後、同じ接続で `begin()` と `drop(tx)` を試すと再取得後は 0 |
| `lock_timeout_rolls_back_one_statement` | 行 A を更新してからロック中の行 B を更新。`innodb_lock_wait_timeout=1` でエラー 1205 | 6110 でトランザクション全体を取り消すと A=0、そのままコミットすると A=1。最後に B=0 を確認 |
| `proxy_disconnect_during_update` | ロック中の UPDATE の応答が来ないまま、プロキシの無通信期限 3 秒を超える | 6117 で 2,980 ms 後に EOF。HAProxy は 3,006 ms で cD。次は 6118。SQLx の警告には rows_affected=0 と出たが、別接続で読んだ値は 1 |
| `next_begin_can_commit_previous_write` | 12 月 14 日、次の借り手が begin してから 1 加算して rollback | 48 では観測値は 0 → 1 → 1。50 では 0 → 0 → 0 |

### 次の借り手と再送で何が確定したか

12 月 14 日の直結試験では、上限 1 本のプールで同じ ID を借り直した。最初の処理に生の START TRANSACTION を使うと、接続 48 の一般クエリログには START TRANSACTION、UPDATE、BEGIN、UPDATE、ROLLBACK の順で残った。観測用セッションの通常の SELECT は 2 回目の BEGIN の前が 0、直後が 1。次の処理が自分の更新を取り消しても 1。[新しいトランザクションの開始による暗黙のコミット](https://dev.mysql.com/doc/refman/8.4/en/implicit-commit.html)と一致する。50 では最初から SQLx の Transaction を使って破棄した。2 回目の BEGIN の前に ROLLBACK があり、全時点で 0 だった。

同日の切断試験では 757 の警告に rows_affected=0、3,004 ms で EOF。観測側でロックを解いて値 1 を確認した上で、アプリから意図的に同じ SQL を再送した。一般クエリログ上も 757 と 758 が同じ owner_id=756 を更新した。観測値は 2。自動リトライの有無を測った試験ではない。

### 何を根拠に更新を判定したか

観測用の接続ごとに `owner_id` の異なる初期値 0 の行を作る。観測側で行をロックし、対象の ID で UPDATE が実行中だと `information_schema.processlist` で確認した。アプリでのキャンセルはその時点から 100 ms 後。観測側の ROLLBACK で行ロックを解き、同じ行を `SELECT ... FOR UPDATE` で読み直した。アプリによる再送は最初の値を読んでから行った。一般クエリログでは 6105 が UPDATE を 2 回、6107 が BEGIN、UPDATE、ROLLBACK、UPDATE の順で実行した。実行ログだけでは確定の有無を判断できない。

- [SQLx の取得キャンセル](https://docs.rs/sqlx/0.9.1/sqlx/struct.Pool.html#method.acquire)では、アイドル接続を取り出した後にキャンセルすると接続を破棄する場合がある。タイムアウト回数と一緒にプールのサイズと新規接続数を取る。
- [SQLx の Transaction](https://docs.rs/sqlx/0.9.1/sqlx/struct.Transaction.html) は未完了のまま破棄するとロールバックを開始する。今回の比較では COMMIT の送信前に破棄した。COMMIT の応答を失った場合は検証対象外。
- [InnoDB のエラー処理](https://dev.mysql.com/doc/refman/8.4/en/innodb-error-handling.html)はエラーの種類と設定によって異なる。試験時の `@@innodb_rollback_on_timeout` は 0。複数の更新を一緒に確定する場合は、1205 のあとでトランザクション全体を明示的に取り消す。
- 通信エラーやアプリの期限切れで更新結果が不明なら、非冪等な加算をそのまま再送しない。依頼 ID で結果を確認できるようにする。ここでは自動再送や重複排除の実装は試していない。切断の時点によって結果は変わり得る。

## 同じ接続を待ったときの取得レイテンシ

別の専用 MySQL で [successful_checkout](tests/queue/mod.rs) を実行した。接続を 2 本用意し、ID 14 を借りたまま、ID 15 が空いている条件と、別の処理が 15 を約 150 ms 保持する条件を各 21 回測った。順序は組ごとに入れ替えた。待つ条件では `timeout` に取得の Future への可変参照を渡し、期限切れのあとに同じ Future を最後まで待った。計測区間の終了時にそれぞれのスパンを閉じた。

| 条件 | 取得開始から保持側の drop 直前まで | 取得全体 | 取得後の ID 照会 |
| --- | ---: | ---: | ---: |
| 1 本空き | 該当なし | 0.938 ms | 0.869 ms |
| 2 本使用中 | 152.879 ms | 154.930 ms | 0.940 ms |

各列は個別の中央値。保持側の drop 直前から取得完了までは中央値 2.185 ms。返却処理と生存確認を含み得るため、キューから取り出す時間だけを表す値ではない。各区間の中央値を足しても全体の中央値にはならない。150 ms は試験で設定した保持時間で、本番の負荷を推定する値ではない。

アプリの取得・照会スパンは各 42 件、取得した ID は全て 15。一般クエリログの TCP 接続は 2 → 4、ID 照会は 44 → 88 で、準備用の 2 接続と 2 照会を含む。MySQL の Connections は観測用の 1 本込みで 13 → 16。Aborted_clients と Aborted_connects は 0 のまま。DB 直結だけで試せる。

```sh
rtk proxy cargo test --release --test pool -- --ignored --nocapture successful_checkout
```

## 実測値を図で読む

[図の一覧](observability/figures.html) は当日のログと読み取り結果をまとめた静的な HTML。Grafana の画面とは別に、ブラウザーで 1120 × 640 ピクセルにして撮影した。URL の末尾に `#idle`、`#queue`、`#retry`、`#transaction`、`#lock`、`#eof` のいずれかを付けると 1 枚だけ表示する。

アイドル接続の図は [直結での計測](results.md#62-秒後のリクエストで何が起きたか) を使った。接続 12 と 11 をそれぞれ返して 62 秒後、再取得直前のアイドル数は 1 本と 0 本。取得スパンでエラー 4031 が出たのは前者だけ。点検時刻は設定と実装からの推定で、`Quit` は一般クエリログから読み取った。

`#index-locks` は [インデックスと分離レベルの 4 条件](design.md#インデックスと分離レベル) を比較したもの。取得時間は各条件 1 回の単独試験から記載した。

## 再現する

[README の起動手順](README.md#起動)を済ませ、同じシェルで直結の 6 件を実行する。テストは実験専用 DB に `pool_lab_probe` を作成する。実行中の更新で通信を切る試験は [任意の手順](README.md#通信切断を試す場合のみ) に含まれる。

```sh
rtk proxy cargo test --release --test pool -- --ignored --nocapture --test-threads=1 failures --skip proxy_disconnect
```

### Grafana にログ、メトリクス、トレースを送る

検証専用の [Grafana otel-lgtm](https://github.com/grafana/docker-otel-lgtm) を同じ Compose プロジェクトで動かす。匿名でダッシュボードを作れるため、ループバックのみに公開する。`POOL_OTLP_PORT` はそのコンテナの OTLP HTTP ポート。`GF_URL` は Grafana の接続先。どちらも実行ごとに変わる。JSON の取り込みはこの環境の同じ UID のダッシュボードを更新する。

```sh
rtk proxy docker compose --profile telemetry up -d --wait observability
export GF_URL="http://$(rtk proxy docker compose --profile telemetry port observability 3000)"
export POOL_OTLP_PORT="$(rtk proxy docker compose --profile telemetry port observability 4318 | rtk proxy cut -d: -f2)"
for file in observability/*.json; do
  rtk proxy curl -fsS -H 'Content-Type: application/json' -X POST "$GF_URL/api/dashboards/db" --data-binary @"$file"
done
rtk proxy cargo test --release --features telemetry --test pool -- --ignored --nocapture --test-threads=1 observe_
```

各試験の出力にある `from`、`to` は UNIX 時刻のミリ秒。下記 URL の FROM、TO、TRACE を対応する試験の値に置き換える。ブラウザーは実行ホストで開く。過去の試験の最後のゲージ値が先頭に見えるときは、今回の最初の送信後まで表示開始を進める。表示期間を 1 秒単位で絞り、比較は同じ実行内で行う。

- `$GF_URL/d/mysql-pool-bursts/bursts?from=FROM&to=TO&kiosk`
- `$GF_URL/d/mysql-pool-replay/replay?from=FROM&to=TO&kiosk`
- `$GF_URL/d/mysql-pool-trace/trace?from=FROM&to=TO&var-trace_id=TRACE&kiosk`

[計測コード](tests/telemetry/mod.rs)は OpenTelemetry 0.33.1 でアプリのイベントを送る。メトリクスは 400 ms 間隔で送信し、グラフは 1 秒刻み。Loki の `{service_name="mysql-pool-lab"}` の `trace_id` から Tempo を開き、アプリのログの MySQL 接続 ID を一般クエリログと照合する。DB 内部の処理時間を直接計測したスパンはない。

### 構成ごとの合計と履歴件数

[依頼の重複試験](design.md#履歴の重複と二重加算を区別する)だけを送るには、上の `observe_` を `observe_duplicates` に置き換える。小さい時間幅なので FROM は `from` の 2 秒前、TO は `to` の 3 秒後にする。送信終了後に開く。TRACE には出力された `trace_id` を指定する。

```text
$GF_URL/d/mysql-pool-duplicate/one-request-two-attempts?from=FROM&to=TO&var-trace_id=TRACE&kiosk
```

[画面](evidence/duplicates.png)の上段は Prometheus の `lab_committed_amount` と `lab_receipts`。ラベルは 3 種類の policy。メトリクスに個別の trace ID は付けていないので再実行が重ならない時間を選ぶ。中段の Tempo は親 1 件と 3 条件の子スパン。計測時間には接続、テーブル作成と削除を含む。下段の Loki は同じ trace ID のアプリログを表示する。12 月 14 日の計測では 3 本目の接続で読んだ (合計, 履歴件数) が (2,2)、(2,1)、(1,1) で 3 箇所とも一致した。トレースとログの紐付けは trace ID と各 span ID を使った。

### 接続の再作成

[observe_bursts](tests/telemetry/bursts.rs) では独立した 2 プールを 10 回ずつ交互に使い、各 100 回、1 回 16 本を借りた。各組の間に 1.5 秒の休止を挟んだ。ログ 20 件を確認し、最後のトレース `bb952a2acc71f3ce03a52c25163572d9` の 2 子スパンと Prometheus の値を照合した。TTL 0 秒で接続 ID は 610 個、破棄は 600 本。30 秒で接続 ID は 16 個、破棄は 0 本。[一般クエリログの集計](results.md#直結で-16-本をまとめて返す)でも、検証ユーザーの TCP 接続は計 626 本、ID 照会は計 3,200 回だった。観測用接続込みの Connections は 4,844 → 5,471。Aborted_clients は 31、Aborted_connects は 0 のまま。

![2 条件の接続 ID 数、破棄数と最終ログ](evidence/bursts.png)

### 取得を待っている場所

[observe_cancellation](tests/failures/writes/telemetry.rs) はグラフ用に次の取得の期限を 2 秒に延ばした独立試験。再送はしない。接続 40 で別々の行を使い、以下の 2 回の各 3 ログと各 7 スパンを照合した。MySQL の一般クエリログで後者のみ BEGIN と ROLLBACK を確認した。

| Trace ID | 更新の待機区間 | 次の取得 | 解除後の再取得と ID 照会 | 別接続で読んだ値 |
| --- | ---: | ---: | ---: | ---: |
| [自動コミット](evidence/trace-autocommit.png) `33a60e59241a4df21a1b626c802aea1e` | 104.05 ms | 2,003 ms | 5.98 ms | 1 |
| [Transaction](evidence/trace-transaction.png) `58bda653db7c225311aad4f73bff08c1` | 105.33 ms | 2,003 ms | 1.80 ms | 0 |

![接続プールの状態、取得期限切れの累計と同一 ID の 6 ログ](evidence/pool-metrics.png)

プール状態のサンプリングは約 80 ms ごと。最初の 2 回は size=1、idle=0。最後に独立して `before_acquire` 内で取得を中断すると size=0 になり、その後、プールが開いた累計が 1 → 2 になる。右の青線は観測した加算結果の累計で、2 回目の行の値が 0 でも 1 のまま。観測用の別接続をプールの本数に含めていない。

再実行でも同じ状態遷移を確認した。アプリとコンテナの時計には差があるため、所要時間は各プロセス内で比較する。再現のために待ち時間と上限を意図的に設定しており、本番での発生頻度や p99 の見積もりには使えない。スクリーンショットを保存したら [終了手順](README.md#コードの検査と終了)で停止する。
