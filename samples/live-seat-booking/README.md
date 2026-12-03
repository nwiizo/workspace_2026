# ライブ予約API

架空の公演の指定席 F-8 と注文 A・B を扱うローカルAPIです。AxumがHTTPを受け付け、Kaniで検証した `Bookings::apply` を呼びます。注文と返金依頼は同じSQLiteトランザクションで保存します。期限切れ・入金・返金完了は手動で送れるイベントです。実決済や時計による自動失効、購入者の認証はこの例の範囲外です。

## 起動

このREADMEのあるディレクトリで実行します。Rustの安定版、Cコンパイラ、SQLiteの開発用ライブラリが必要です。

```sh
cargo run --locked -p booking-api
```

既定の待ち受け先は `127.0.0.1:3000`、保存先はカレントディレクトリの `last-seat.sqlite3` です。`BOOKING_PORT` と `BOOKING_DB` で変更できます。ポートに `0` を指定すると空きポートを選び、起動時にURLを表示します。新しい公演として最初から試すには、新しいDBファイル名を指定します。

## Aの入金通知が遅れたとき

空のDBで起動し、別のターミナルで順に実行します。

```sh
base=http://127.0.0.1:3000
curl -sS -X POST "$base/orders/A/events/hold"
curl -sS -X POST "$base/orders/A/events/expire"
curl -sS -X POST "$base/orders/B/events/hold"
curl -sS -X POST "$base/orders/A/events/paid"
curl -sS "$base/orders/B"
```

4回目のPOSTは `{"order":"A","seat":"F-8","status":"refund_pending","refund_jobs":1}`、最後のGETは `{"order":"B","seat":"F-8","status":"held","refund_jobs":0}` を返します。`seat` は注文対象の席番号で、確保の有無は `status` で分かります。Aの `paid` を再送しても依頼は1件のままです。Bに `paid` を送ると予約が確定します。Aに `refund-settled` を送ると返金済みになります。処理済みの返金依頼も履歴として数えます。

| メソッド | パス | 動作 |
| --- | --- | --- |
| GET | `/orders/{AまたはB}` | 指定した注文の状態と返金依頼数 |
| POST | `/orders/{id}/events/hold` | 空席を取り置く。先客がいる場合は409 |
| POST | `/orders/{id}/events/expire` | 仮予約の期限切れを通知する |
| POST | `/orders/{id}/events/paid` | 入金を通知する。失効後なら返金依頼を記録する |
| POST | `/orders/{id}/events/refund-settled` | 返金完了を記録する |

イベントの本文は不要です。成功は200、現在の状態では受理できない操作は409で、どちらも注文のJSONを返します。未知の注文とイベントは404です。

## 検証

```sh
cargo test --workspace --all-targets
cargo build --locked -p booking-api
sh api/tests/http.sh "$(cargo metadata --no-deps --format-version 1 | jq -r .target_directory)/debug/booking-api"
```

HTTPテストは `curl` と `jq` を使い、一時DBと空きポートでサーバーを実際に起動します。遅着・再送・再起動後の永続化、同じ席への並行申込みで一方が409になることを確認します。

Kani 0.68.0で、予約仕様として守る条件をまとめて検証できます。

```sh
cargo kani -p last-seat --exact \
  --harness proofs::preserves_capacity --harness proofs::first_hold_gets_the_seat \
  --harness proofs::late_payment_and_retries --harness proofs::refund_waits_for_its_completion \
  --harness proofs::refund_instruction_matches_order_history
```

最初の2件では席数と空席への最初の申込みを、後の3件では入金・返金通知と注文別の返金指示を検証します。最後の検証では、空席から始めて任意の注文を1件観察します。返金待ち・返金済みの注文にだけ過去の指示が1回あり、その後にどの注文がどの通知を受けても対応が保たれることを帰納的に確かめます。保存先のSQLiteについては、上の `cargo test` に含まれる `failed_refund_insert_rolls_back_the_order_update` が返金依頼のINSERTを実際に失敗させ、注文の巻き戻しと再送後の件数を確認します。

比較用の `proofs::candidate_four_events` は二重確定を4操作で調べて成功します。`proofs::candidate_five_events` と `proofs::candidate_four_events_preserves_capacity` は、意図的に誤った実装に対して反例を出す検証です。

正しい実装でも、帰納法に使う条件を「同時に確定した注文が2件はない」まで弱めると、次の1操作でこの条件が破れます。1行目の検証は意図的に失敗します。2行目のRustテストは空席から新しい状態が見つからなくなるまで全操作をたどり、到達する32状態に反例の出発点が含まれないことを確認します。

```sh
cargo kani -p last-seat --exact --harness proofs::no_double_confirmation_is_too_weak_for_induction -Z concrete-playback --concrete-playback=print
cargo test -p last-seat --test checkout reachable_states_from_empty
```

空席から「Aが返金待ち、Bが仮予約」に到達できるか、また入金処理を書き換えたときに何が変わるかは、次の2件で比較できます。

```sh
cargo kani -p last-seat --exact --harness proofs::reach_refund_while_other_order_holds
cargo kani -p last-seat --exact --harness proofs::compare_refund_effect_after_rewrite
```

前者の `cover!` は3操作で `UNSATISFIABLE`、4操作で `SATISFIED` になります。後者では比較用の実装が更新後の状態から返金指示を作り直します。注文状態は一致しますが、返金待ちの注文に入金通知が再送されると指示が異なるため、この検証は意図どおり失敗します。

検証の前提で期限切れの注文を除くとどうなるかは、次の2本で比較できます。

```sh
cargo kani -p last-seat --exact --harness proofs::late_payment_and_retries --harness proofs::late_payment_excluded_by_assumption
```

同じ入金処理とアサーションを使い、どちらも検証は成功します。出力中の `late payment is in scope` に注目してください。通常の検証では `SATISFIED`、期限切れを除いた比較用の検証では `UNSATISFIABLE` です。後者では、期限切れの注文を返金に回す分岐を一度も調べていません。

販売方針を決めるときは、まず座席の条件だけを照合し、次にその方針どおりに予約関数が動くかを調べられます。

```sh
cargo kani -p last-seat --exact --harness proofs::compatible_promises_after_late_payment --harness proofs::a_held_seat_waits_for_its_own_payment_or_expiry
cargo test -p last-seat --test checkout reachable_refund_wait_has_a_repeatable_loop_and_an_exit
```

最初のハーネスは予約関数を呼ばず、Aの確定・Bの仮予約維持・席数上限のうち2条件ならどの組も両立し、3条件を合わせたときだけ `UNSATISFIABLE` になることを調べます。Aへの約束を返金待ちに変えると3条件が両立します。次のハーネスは実際の関数を呼び、仮予約した人への最初の入金か期限切れまで、その人の席が保たれることを1操作ずつ検証します。

Rustテストでは空席から返金待ちを作り、入金の再送で両注文の状態が元に戻り、返金指示も増えないことを確認します。同じ入力を何回でも繰り返せるモデルなので、完了通知が来ない履歴を組み立てられます。同じ地点で本人の完了通知を処理すると返金済みになります。
