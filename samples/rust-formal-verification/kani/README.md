# Kani Discount Verification

`DiscountRate` の境界条件、割引計算の整数安全性、丸める順序による差をKani 0.68.0で検証するサンプルです。

## 通常の Rust 品質ゲート

```sh
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all --all-targets
```

通常のunit testに加え、Proptest 1.11.0で同じ事後条件を256ケース検査します。これは生成した入力を試すテストであり、入力範囲の網羅を証明するものではありません。`failing` featureには、意図的に壊した実装から反例を縮小するignored testも置いています。

## Kani

請求額の端数を切り捨てる実装と、値引き額を切り捨ててから引く変更案も比較できます。199円の10%引きでは179円と180円に分かれます。Kani 0.68.0で次の検証を実行します。

```sh
cargo kani -p kani-discount-verification --exact --harness verification::rounding_rules_can_disagree
cargo test -p kani-discount-verification rounding_rules_differ_by_one_yen_exactly_when_the_discount_is_fractional
```

正しい実装だけを検証します。

```sh
cargo kani --harness valid_rate_round_trips \
  --harness invalid_rate_is_rejected \
  --harness discounted_price_never_increases
```

意図的な境界条件の誤りを検出します。このコマンドは失敗することが期待値です。

```sh
cargo kani --harness detects_off_by_one_constructor
```

意図的な中間演算のオーバーフローを検出します。このコマンドも失敗することが期待値です。

```sh
cargo kani --harness detects_intermediate_overflow
```

正例の成功と誤例の失敗をまとめて確認するCI向けscriptも用意しています。

```sh
./scripts/verify.sh
```

## 実測結果

Kani 0.68.0で境界値と整数安全性の3本が成功し、丸め方を比較する4本目では「答えが違う入力がある」という `cover!` が `SATISFIED` になりました。検証スクリプトはこの到達結果に加え、意図的な誤例が割引率の境界違反と乗算のオーバーフローでそれぞれ失敗したことを診断メッセージで確認します。

Rustのテストでは全6,619,136組で切り捨ての不等式と2通りの丸め方の差を照合します。テストはドメイン4件、Proptest 1件、Axumの結合テスト2件です。

Axumサービスも同じdomain crateを呼びます。

```sh
cargo run -p kani-discount-service
curl -H 'content-type: application/json' \
  -d '{"price":1000,"discount_percent":25}' \
  http://127.0.0.1:3000/quotes
```

実際の応答は`{"original_price":1000,"discount_percent":25,"final_price":750}`でした。101%の入力はHTTP 422と`{"code":"invalid_discount_percent"}`を返します。
