# 100%引きは受け付け、101%引きは断る

[Anneal](https://github.com/google/anneal) で、[Kani版](../kani/src/lib.rs) の
`DiscountRate::new` から取り出した条件を検証します。
[Rustの関数](src/lib.rs) は整数の割引率を `u8` で受け取り、100以下なら `true` を返します。
上限を101に変えてもRustの型検査は通ります。

## 検証結果

2026-12-13に、Leanの仕様と証明を固定し、Rustの比較式だけを変えて確認しました。

| Rustの比較式 | Rustのテスト | Anneal 0.2.0-alpha.18 | Annealの終了コード |
| --- | --- | --- | --- |
| `rate <= 100` | 全256通りで一致 | `crate_verified` | 0 |
| `rate <= 101` | 101を誤って受理 | `proof_failed` | 1 |
| `rate < 101` | 全256通りで一致 | `proof_failed` | 1 |

下の2例はどちらも [Proof.lean](proof/Proof.lean) の `run` で止まりました。
101という反例を示したのはRustのテストです。Annealの診断は、
記号実行で得た式と証明が期待する式の不一致を示しました。

正例では `is_valid_discount` だけを含むクレート全体を検証しました。
Lean 4.35.0と外部検査器 `con-ron` を使い、検証記録では `audit.replay` が
`true`、`sorry` は0件、`taint_reasons` は空でした。
AnnealはStage 0の実験段階です。結果はコンパイラによるMIRの抽出やAnnealの実行モデル、
検証環境などを信頼する前提で、配布バイナリとソースの対応までは確認しません。

## Rustで境界を調べる

このディレクトリで実行します。RustのテストにはAnnealもLeanも不要です。

```sh
cargo test --workspace --all-targets
```

[テスト](tests/discount.rs) は0、100、101、255を個別に確認し、
さらに全256通りを「100円の商品から割引額を引いて、残額が負にならないか」と照合します。
たとえば101%では残額が−1円になるため、期待値は `false` です。

## Annealで実装と仕様を照合する

配布版のツールチェーンはglibcを使うx86-64 Linux向けです。
Rust 1.89以上とCargo、Cコンパイラ、bubblewrap、jqを用意します。
この手順では、Linuxのユーザー名前空間を使ってbubblewrapを実行できる環境を想定しています。

```sh
cargo install --locked cargo-anneal@0.2.0-alpha.18
cargo anneal setup
./scripts/verify.sh
```

[検証スクリプト](scripts/verify.sh) は正例を検証したあと、一時ディレクトリで
`rate <= 100` を `rate <= 101` に変え、同じ仕様と証明を使います。
後半はAnnealの失敗が期待値です。ツールの起動失敗やタイムアウトを検出成功に数えないよう、
終了コードとJSONの検証結果を照合します。

正例の検証記録を残すには、次のコマンドを使います。

```sh
work=$(mktemp -d)
cargo anneal verify --manifest-path Cargo.toml --proof-dir proof \
  --artifacts "$work/artifacts" --receipt-out "$work/receipt.json"
jq '{status, taint_reasons, elaboration_sandbox, replay: .audit.replay}' "$work/receipt.json"
cat "$work/artifacts/capture/Captured.lean"
```

### 今回の実行環境

Apple SiliconのMacでRustのテストを実行しました。ARM版Linux上でRosettaを使うと、
公式の `zero()` の例も割引率の例もMIR抽出時にRosettaの実行ファイルが検出され、
`tool_failed`（終了コード2）で停止しました。

そこでQEMUでx86-64版Debian 13を起動しました。CLIは公開された同じバージョンの
crateからクロスコンパイルし、SHA-256を照合して `setup --local-archive` で展開した
公式ツールチェーンを移して使いました。サンドボックスは `linux_bwrap` です。
正例1回の検証記録は約24分29秒でした。エミュレーション環境で他の検証も並行していたため、
他ツールとの速度比較には使えません。

## 同じ結果になる書き換えを試す

`rate < 101` も整数の0〜100を受理します。一時ディレクトリで実装だけを変え、
Rustのテストと、元の実装に対する証明をもう一度実行します。

```sh
other=$(mktemp -d)
cp -R Cargo.toml src tests proof "$other/"
sed 's/rate <= 100/rate < 101/' src/lib.rs > "$other/src/lib.rs"
cargo test --manifest-path "$other/Cargo.toml" --all-targets
cargo anneal verify --manifest-path "$other/Cargo.toml" --proof-dir "$other/proof"
```

全入力で答えが同じでも、MIRの比較命令は `le` から `lt` に、定数は100から101に変わります。
今回の証明では、記号実行で得た式が「100以下」と一致することを `rfl` で示しています。
「101未満」と「100以下」が整数で同値だと示す手順を含まないため、元の証明はここで止まります。
この例では、証明の失敗だけで割引率の判定を誤ったとは判断できません。

## 証明の読み方

1. [Spec.lean](proof/Spec.lean) の `discountRule` が仕様です。
   Annealは整数の値を128ビットで保持します。`truncateBits .i8 bits = bits` は
   下位8ビットに収まる全入力を選びます。101以上も検証対象です。
   処理が終了し、結果が `Nat.ble bits.toNat 100` と一致することを求めます。
2. [Proof.lean](proof/Proof.lean) の `run` は、Rustコンパイラから取り出した
   `Captured.body_0` を記号実行します。入力を変数のまま扱い、
   MIRの4つの文と戻り命令をたどると、100との比較になることを示します。
3. `verify` は、すべての有効な引数をその変数で表せることと、
   記号実行の結果が仕様に一致することを示します。MIRの形や命令数が変わると、
   同じ意味の実装でも `run` の証明は書き直しになる場合があります。

この証明には割引額の計算、丸め方、HTTPでの入力処理は含みません。
料金計算の性質は [Lean版](../lean/Discount.lean)、固定幅整数のオーバーフローや
丸め方の違いは [Kani版](../kani/README.md) で扱います。

## 参照先

- [使用したリリース 0.2.0-alpha.18](https://github.com/google/anneal/releases/tag/anneal-v0.2.0-alpha.18)
- [対象範囲と検証結果の読み方](https://github.com/google/anneal/blob/anneal-v0.2.0-alpha.18/docs/alpha.md)
- [MIRの記号実行と検証条件の関係](https://github.com/google/anneal/blob/anneal-v0.2.0-alpha.18/theory/Anneal/MirSymExec/Exec.lean)
