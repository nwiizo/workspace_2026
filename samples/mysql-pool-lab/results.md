# MySQL の接続をいつ作り直したか

2026-12-13 に hdymac で [再現試験](README.md) を実施した。`mysql_async` の既定値で接続を 16 本まとめて返すと 10 本が残った。次に 16 本を借りるとき、足りない 6 本を作り直した。SQLx では MySQL が先に切った接続を借りると、SQL が成功しても接続の取得に時間がかかった。

## 直結で 16 本をまとめて返す

1 本借りるたびに接続 ID を読み、そのまま保持する。16 本そろったら全て返し、返却処理を待つ。これを 100 回繰り返した。16 本を保持する区間はあるが、SQL を同時に 16 件送信してはいない。待ち行列に次の利用者がいないため、余った接続を捨てる条件がそろう。

各行は 1,600 回の取得。接続 ID には初回分を含め、再作成は最初の 16 本を除いた数とした。時間は他の試験を同時に動かさなかった回の値で、単位は µs。列の 2 値は順に p95 と p99。

| クライアントと設定 | 接続 ID 数 | 再作成 | 接続取得 p95 / p99 | ID 照会 p95 / p99 |
| --- | ---: | ---: | ---: | ---: |
| mysql_async、既定の保持条件 | 610 | 594 | 2,304 / 2,784 | 727 / 805 |
| mysql_async、`inactive_connection_ttl=30s` | 16 | 0 | 1 / 33 | 778 / 871 |
| SQLx、`max_connections=16` | 16 | 0 | 734 / 1,777 | 736 / 877 |
| mysql、既定のプール | 16 | 0 | 732 / 1,202 | 744 / 1,120 |

**破棄 600 本と再作成 594 本は両立する。** `mysql_async` の既定値では毎回 6 本を閉じ、100 回の返却で `discarded_superfluous_connection` は 600 になった。次の取得があるのは最初の 99 回だけなので、作り直したのは 594 本だった。

別途、[グラフ用の試験](failures.md#接続の再作成)で `mysql_async` の 2 条件を計測した。一般クエリログで検証ユーザーの TCP 接続は 4,830 から 5,456 へ増えた。増加分の 626 本は、アプリで数えた接続 ID の合計（610 ＋ 16）に一致する。ID 照会は 16,187 から 19,387 へ増え、こちらも 1,600 回ずつ 2 条件で計 3,200 回の取得と一致した。

[MySQL の Connections](https://dev.mysql.com/doc/refman/8.4/en/server-status-variables.html#statvar_Connections) は 4,844 から 5,471 へ増えた。差分の 627 回には観測用接続が 1 回含まれる。`Aborted_connects` と `Aborted_clients` の増加はともに 0。

表の 4 条件を 3 回ずつ試し、全てで接続本数は一致した。最初の 2 回は別の試験のアイドル待ちと時間帯が重なった。mysql_async の TTL 30 秒で取得 p99 は 1,820、18、33 µs と動いた。初回の 16 本がちょうど 1% を占める条件であり、p99 は小さな揺れにも敏感だった。接続数と処理の経路を確認する試験で、クライアント間の速度比較には使えない。

### なぜ設定が効いたか

- mysql_async の既定は下限 10、上限 100。`inactive_connection_ttl` が 0 なら返却時に下限まで保持し、正ならいったん上限まで保持できる。[保持数の計算](https://docs.rs/mysql_async/latest/src/mysql_async/opts/mod.rs.html#531-544)と[返却処理](https://docs.rs/mysql_async/latest/src/mysql_async/conn/pool/recycler.rs.html#58-82)で確認した。
- SQLx の `min_connections` は維持したい本数。同期版 [mysql のプール](https://docs.rs/mysql/latest/src/mysql/conn/pool/mod.rs.html#224-248) も、下限 10 本を超えた 6 本を再利用できた。

## 4 本のうち 1 本だけが必要な時間帯を挟む

HAProxy の無通信タイムアウトを 3 秒にした。4 本を返し、約 400 ms ごとに 1 本ずつ 10 回借りて返し、再び 4 本を確保した。

| 実装 | 低負荷の 10 回に使った ID | 元の 4 本のうち再利用できた数 | 新規接続 |
| --- | --- | ---: | ---: |
| mysql_async | 11518 のみ | 1 | 3 |
| SQLx | 11511、11513、11515、11517 | 4 | 0 |

[mysql_async](https://github.com/blackbeam/mysql_async/blob/ce4b27698c50fb945d8c9ff8c40a2a646be50b12/src/conn/pool/mod.rs#L287-L319) は最後に返った接続を優先した。SQLx はこの試験で 4 本を順番に使い、各接続の無通信時間が 3 秒に達しなかった。全ての通信が途切れる時間帯には、この差は効かない。

mysql_async では `create_failed` が 3 増えた。Rust のこの試験だけを再実行して照合したところ、HAProxy の約 3 秒でのタイムアウトは 3 件、MySQL の `Aborted_clients` は 40 から 43 に増え、`Aborted_connects` は 1 のままだった。切れた接続を検査で見つけても [cancel_connection を呼び](https://github.com/blackbeam/mysql_async/blob/ce4b27698c50fb945d8c9ff8c40a2a646be50b12/src/conn/pool/futures/get_conn.rs#L119-L142)、そこで [create_failed を加算する](https://github.com/blackbeam/mysql_async/blob/ce4b27698c50fb945d8c9ff8c40a2a646be50b12/src/conn/pool/mod.rs#L241-L253)。今回の増加は再利用時の切断検知で説明できる。

## 62 秒後のリクエストで何が起きたか

`minute` は SQLx から MySQL に直結し、上限 1 本のプールを 2 つ同時に作る。プール作成から約 1 秒後に ID を読み、接続を返したあと 62 秒待って再取得した。MySQL の [wait_timeout](https://dev.mysql.com/doc/refman/8.4/en/server-system-variables.html#sysvar_wait_timeout) は 60 秒。ログと `tracing` を照合した。各条件 1 回で、時間は ms。

| `idle_timeout` | 再取得直前のアイドル本数 | 接続 ID | 取得 | ID 照会 |
| --- | ---: | --- | ---: | ---: |
| 55 秒 | 1 | 12 → 14 | 3.849 | 0.808 |
| 20 秒 | 0 | 11 → 13 | 4.100 | 0.916 |

55 秒設定では `acquire` の ping で 4031 が出た。20 秒設定の ID 11 は一般クエリログで接続から 40.005 秒後、最初の ID 照会から 38.999 秒後に `Quit` が記録された。TCP 接続は 4 本。観測用接続 1 本を含む `Connections` は 10 → 15、`Aborted_clients` は 0 → 1、`Aborted_connects` は 1 のまま。直結 12 件の一括実行でも本数と ID の切り替わりを確認した。

### 別の実行で経路も変えたとき

MySQL と HAProxy の無通信タイムアウトを 60 秒にそろえた。下表はそれぞれ 1 回の再取得。時間は ms。`tracing` を有効にし、複数の条件を同時に走らせた。

| 条件 | 取得直前のアイドル本数 | 接続 ID の変化 | 取得 | ID 照会 |
| --- | ---: | --- | ---: | ---: |
| SQLx 直結、期限 55 秒 | 1 | 8811 → 11508 | 3.786 | 0.767 |
| SQLx ＋ HAProxy、期限 55 秒 | 1 | 8812 → 11510 | 4.115 | 1.014 |
| SQLx ＋ HAProxy、期限 20 秒 | 0 | 8813 → 11509 | 3.604 | 0.825 |
| mysql_async ＋ HAProxy、既定 | 1 | 8814 → 11506 | 4.598 | 1.012 |
| mysql_async ＋ HAProxy、下限 10、下記の TTL | 1 | 8815 → 11505 | 4.381 | 1.054 |
| mysql_async ＋ HAProxy、下限 0、下記の TTL | 0 | 8816 → 11507 | 4.301 | 1.019 |

どの経路でも ID 照会は成功した。事前に閉じれば切断済みの接続を拾わずに済むが、低負荷で使える接続が 0 本なら次のリクエストで新規接続が必要になる。

### SQLx のアイドル期限と点検周期

SQLx は直結の 8811 とプロキシ経由の 8812 の両方で、`acquire` スパンに MySQL の無通信切断エラー 4031 が出た。その後に別 ID の `Connect`、セッション初期化、ID 照会が続いた。別の単独試験では HAProxy が接続開始から約 61 秒で [cD](https://docs.haproxy.org/3.2/configuration.html#8.5) を記録し、SQLx が EOF を検出した。DB とプロキシの両方が 60 秒だと、先に切る側は固定されない。

SQLx 0.9.1 では、[定期処理](https://github.com/transact-rs/sqlx/blob/30f4eae0793ecaafbf6808623c84ff57e8001222/sqlx-core/src/pool/inner.rs#L520-L590)の周期は有効な `idle_timeout` と `max_lifetime` の短い方。既定はそれぞれ 10 分と 30 分。今回はプール作成の約 1 秒後に接続を返した。55 秒後の巡回時点でアイドル期間は約 54 秒だった。20 秒設定では接続 8813 の `Quit` は接続開始から約 40 秒後だった。設定値は切断時刻を保証しない。負荷や巡回の遅れを含め、外部より先に閉じたかを確認する。

### mysql_async の下限とタイマー

下限だけを変えた 2 ケースでは `inactive_connection_ttl=30s`、`ttl_check_interval=2s`、`conn_ttl=50s` とした。下限 0 の 8816 は約 32 秒後に `Quit` を記録した。下限 10 の 8815 は残り、次に借りるときに期限切れで破棄された。実装では[定期的なアイドル回収](https://github.com/blackbeam/mysql_async/blob/ce4b27698c50fb945d8c9ff8c40a2a646be50b12/src/conn/pool/ttl_check_inerval.rs#L47-L75)が下限超過分を対象にし、[最終 I/O からの期限](https://docs.rs/mysql_async/latest/src/mysql_async/conn/mod.rs.html#1210-1224)は貸し出し時にも検査する。作成時からの絶対寿命 `abs_conn_ttl` は今回使っていない。

## 再接続と区別したい症状

| 症状 | 観測したこと | 切り分け |
| --- | --- | --- |
| 取得は成功し、次の SQL が失敗する | SQLx の `test_before_acquire(false)` で 3 秒切断後の照会が EOF になった | 生存確認を外す前に、取得時と実行時のエラーを分ける。実行中に切れた更新 SQL の自動再送は検証していない |
| 接続が増えず取得だけ遅い | 1 本を占有すると SQLx は約 103 ms 後に `PoolTimedOut` | 使用中の本数と保持時間、空き待ちを調べる |
| 前の処理の設定が残る | 同一接続を再取得すると、SQLx は `@pool_marker` が残り、mysql と mysql_async は既定のリセットで消えた | 利用者ごとの状態を接続に残さない。リセットの省略は分離への影響も確かめる |
| 同じ ID を使っても通信が続く | mysql_async はどちらの保持条件でも 1,600 回リセットした。SQLx では既定で取得時と[返却時](https://docs.rs/sqlx-core/latest/src/sqlx_core/pool/connection.rs.html#307-324)に ping がある | 接続取得、SQL、返却を分ける。上表の取得時間と照会時間の合計では全コストを表せない |

更新実行中の切断、アプリによる明示的な再送、ロック待ちとトランザクションについては [追加の試験結果](failures.md) を参照。

## 検証範囲

Rust 1.100.1、SQLx 0.9.1、mysql_async 0.37.1、mysql 28.0.4。クライアントは macOS arm64、MySQL Community Server 8.4.13 と HAProxy 3.2.28 は同じマシンの Colima 上で動かした。検証専用の TCP 接続で TLS は使わず、一般クエリログを有効にした。HAProxy の接続先は 1 台。本番トラフィックや複数台への分散は再現していない。API 全体の p95 / p99 の変化はこの試験からは推定できない。
