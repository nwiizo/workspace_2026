# 依頼 ID、外部キー、行ロックを MySQL 8.4 で調べる

hdymac の MySQL 8.4.13 に SQLx 0.9.1 から直結した。MySQL の一般クエリログ、アプリの tracing、実行前後のグローバルステータスと InnoDB のデッドロック記録を照合した。対象は専用の空の DB。テーブルは通常の InnoDB テーブルで、成功時に削除する。既存データのある DB では実行しない。

[起動](README.md#起動)のあと同じシェルから実行する。1 行目は 5 件、2 行目はインデックスの試験のみ。失敗してテーブルが残った場合は、ログを先に保存して専用の Compose を終了し、空の DB でやり直す。

```sh
rtk proxy cargo test --release --test pool -- --ignored --nocapture --test-threads=1 design
rtk proxy cargo test --release --test pool -- --ignored --nocapture --test-threads=1 design::contention
```

## 履歴の重複と二重加算を区別する

2026-12-14 に [check_then_write](tests/design/duplicate.rs) を実行した。所有者 7、依頼 42、加算量 1、合計の初期値 0。REPEATABLE READ の別々のトランザクションで通常の SELECT COUNT(*) を実行し、どちらも 0 を読んだことを確認してから書き始める。A は加算、履歴の登録、コミットまで進める。B は再検索せず同じ順で書く。競合の順序を固定しており、現実の発生頻度は測っていない。

| 履歴のキー | B の INSERT とその後の操作 | 合計 | 依頼 42 の履歴 |
| --- | --- | ---: | ---: |
| 連番のみ | 成功して COMMIT | 2 | 2 件 |
| 連番と UNIQUE (owner_id, request_id) | 1062 のあと COMMIT | 2 | 1 件 |
| 同上 | 1062 のあと ROLLBACK | 1 | 1 件 |

合計と件数は 3 本目から読み直した。[InnoDB の重複キーエラー](https://dev.mysql.com/doc/refman/8.4/en/innodb-error-handling.html)で通常の INSERT が取り消されても、直前の加算は自動では取り消されない。COMMIT は問題の再現のために明示的に送った。履歴が 1 件であることだけを成功条件にすると、中央の失敗を見落とす。

[Grafana の画面](evidence/duplicates.png)は [計測手順](failures.md#構成ごとの合計と履歴件数) で同じ処理を実行した回。一般クエリログでも 28 と 29 の検索が両方とも最初の UPDATE より前で、29 が 2 回目の加算と履歴への挿入を試みたあとに COMMIT した。別の 31 と 32 の組では 32 が ROLLBACK した。エラー番号は Rust 側で確認した。

## 同じ依頼を 2 接続から渡す

[repeated_request](tests/design/replay.rs) で同じ所有者 7 と依頼 42 を連番だけの表へ 2 件挿入できた。後から 2 列の一意制約を追加すると 1062。次に親の合計と、複合主キーを持つ子の履歴を用意した。

初回は子から挿入したところ、同時実行で 1213 が発生した。専用環境の管理接続から `SHOW ENGINE INNODB STATUS` の直近の記録を取得。一般クエリログの順序と照合すると、更新側は子の PRIMARY に X を保持して親の PRIMARY に X を要求し、挿入側は親に S を保持して子に S を要求していた。後者がロールバックされた。再現用の child_first は一方の INSERT を確認してから他方で UPDATE を試す。7 秒で打ち切り、どちらが被害側になっても 1213 が 1 件出ることを確認し、生き残った側もロールバックする。デッドロック検出が有効な前提。

本処理では親を先に FOR UPDATE でロックする。3 回とも同時に 1 を加える 2 件が Applied(1) と Replayed(1)。別の依頼 43 で 5 加算後も 42 の再送には 1 が返った。加算量を 9 に変えた再送は Conflict。所有者 7 の合計は 6、履歴は 2 件。所有者 8 の 42 は独立に 2 を加算した。途中で明示的にロールバックする対照試験では合計 0、履歴 0 件。実ネットワークで COMMIT 応答を喪失させた試験ではない。

3 回のうち初回は接続 42 と 43 の FOR UPDATE がともに 42 の COMMIT より前に届き、43 の INSERT はそのあとだった。各接続が待った時間は一般クエリログだけでは確定できない。

## 存在するカウンターと存在する組

[foreign_key_scope](tests/design/mod.rs) は `@@restrict_fk_on_non_standard_key=1` を確認。親の (7,1)、(7,2)、(8,3) に対して、先頭のテナントだけを参照する制約は 6125。制約なしで (7,3) を子の参照先にすると、LEFT JOIN で孤立行が 1 件。複合外部キーの追加は 1452。不整合を取り除くと追加でき、以降 (7,3) の参照は 1452、(7,1) は成功。参照中の親の削除は 1451。別々のテナントを認可する処理までは扱わない。

外部キーを付ける前の 1 件を一覧表示する場合も比較した。(tenant_id, counter_id) の内部結合は 0 件。受付だけを tenant_id=7 に絞り counter_id のみで結合すると親の tenant_id=8 が返った。後者には結合条件の誤りも必要で、外部キーの欠落だけで他テナントの行が返ったわけではない。

`columns_can_redirect_update` は [列の入れ替え](tests/receipt_columns.sql) を SQLx で実行し、3 行の各列を検査する。同じ SQL を手動で試す場合は次のコマンドを使う。

```sh
rtk proxy docker compose exec -T db sh -c 'MYSQL_PWD="$MYSQL_PASSWORD" mysql -u "$MYSQL_USER" -BN pool_lab' < tests/receipt_columns.sql
```

依頼 1 でカウンター 2 に 1 加算する。列の移動前、移動後、移動後に列名を明記の順で (tenant_id, request_id, counter_id) は (7,1,2)、(7,2,1)、(7,1,2)。すべて複合外部キーの検査に通った。受付表に基づいて UPDATE JOIN すると、(カウンター 1, カウンター 2) は (0,1)、(1,0)、(0,1)。各回ともトランザクション内で更新後の値を読んでからロールバックした。

## インデックスと分離レベル

[index_and_pool](tests/design/contention.rs) では ID 67 のトランザクションを開いたまま、別の上限 1 本のプールで 1 番を更新し、次の取得を並行して試みた。以下は単独実行。A は 128 番を 1 件更新してから B を開始し、比較ごとにロールバック。分離レベルを変えたのは A。B は自動コミット。キー追加の前後で 4 条件を同じ順に実行した。

| A の分離レベル | EXPLAIN の type / key / rows | B の ID | B の結果 | 取得までの時間または打ち切り |
| --- | --- | ---: | --- | ---: |
| REPEATABLE READ | index / PRIMARY / 128 | 68 | 1205 | 151.997 ms で打ち切り |
| READ COMMITTED | index / PRIMARY / 128 | 69 | 成功 | 2.729 ms |
| REPEATABLE READ | range / by_sku / 1 | 70 | 成功 | 2.316 ms |
| READ COMMITTED | range / by_sku / 1 | 71 | 成功 | 2.557 ms |

取得は next_acquire 内の timeout が返った直後まで。150 ms は Tokio に渡した期限。update_id_1 のスパンは接続を手放すまで。比較ごとに同じ接続 ID を再取得した。単独実行の前後で Innodb_row_lock_waits は 19 → 20、Innodb_row_lock_time は 5,038 → 6,038 ms。Connections は 66 → 72（観測用 1 本を含む）。一般クエリログでも 67 と 68 でそれぞれ 128 番、1 番の更新を確認。ほかに 3 回繰り返し、同じ条件でのみ取得期限切れを再現。rows は推定値でいずれの試行でも同じとは限らない。ロックしたレコード数は直接測っていない。

## 接続の終了

当初の 3 件（repeated_request、foreign_key_scope、index_and_pool）の試験中に生の MySqlConnection を 4 本そのまま drop した回では、Aborted_clients が 4 → 8。プールの 4 本だけに Quit が出ていた。生の接続でも close().await を実行すると、3 回とも Aborted_clients は 8 のまま。終了方法で変化するため、切断数だけで障害とは判断しない。
