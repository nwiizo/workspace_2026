# Latency — Rust samples

Pekka Enbergの[Latency](https://learning.oreilly.com/library/view/latency/9781633438088/)（Manning）の主張を、Rustで動かして確かめるサンプル集。
章ごとのcrateが、本の式や例を再現するテストと、手元のマシンで測る実験用のバイナリを持つ。
以下の実装と実験条件はこのサンプル用に作成したもので、書籍の公式サンプルではない。

中心は[bookstore](crates/bookstore/)で、本が章をまたいで例に使うオンライン書店（5.1節）を、本の例が出発する素朴な形で作り、章の順に技法を当ててレイテンシを縮める。章ごとのcrateは、各段の「なぜ効くか」を単独で確かめる実験として残す。
既存のシステムのどこをRustに置き換えるかは、Lily Mara、Joel Holmesの[Refactoring to Rust](https://learning.oreilly.com/library/view/refactoring-to-rust/9781617299018/)（Manning）の関係する章も参照する。
ブラウザ側の主張が重なる箇所は、Addy Osmaniの[Web Performance Engineering in the Age of AI](https://learning.oreilly.com/library/view/web-performance-engineering/9798341660182/)（O'Reilly）も参照する。`long_tasks`は、その長いタスクの分割（RAIL、INP）を停止するサーバーで確かめる。

## 構成

| crate | 対応する節 | 内容 |
|---|---|---|
| [latency-measure](crates/latency-measure/) | 2.5、2.6 | 分布の要約（最近傍順位のパーセンタイル）、ヒストグラムとeCDFの表示、`Latency_secs`形式のCSV、一定間隔で送るための`sleep_until` |
| [ch01-basics](crates/ch01-basics/) | 1.2、1.5、1.6 | メモリ階層のポインタ追跡、洗濯のパイプライン、ビジーポーリングと眠る待ち方の比較 |
| [ch02-modeling](crates/ch02-modeling/) | 2.1、2.2、2.4、2.5、2.6 | リトルの法則、アムダールの法則、ファンアウトとクォーラム、停止するサーバーでの協調的省略、停止の長さを変えたときのテール、TCP接続によるRTT計測 |
| [ch03-colocation](crates/ch03-colocation/) | 1.5、3.1、3.2.1、3.3.2、3.5 | 光ファイバーでの往復の下限、同じSQLiteを同じプロセスとTCP越しで呼ぶHTTP API、Nagleのアルゴリズム、コア間のピンポン、往復回数と帯域幅のエミュレーション |
| [otel-observability](crates/otel-observability/) | 10.7、2.2、2.5 | OpenTelemetryのヒストグラム（単位・既定の境界・指数）から推定するパーセンタイル、ヘッドとテールのサンプリング、スパンの計装コスト、バッチのキューの取りこぼし、OTLPでCollector・Jaeger・Prometheus・Lokiへ送るデモ |
| [ch04-replication](crates/ch04-replication/) | 4.2、4.4.4、4.5、4.8 | 可用性のナイン、非同期・過半数・同期の複製の書き込みレイテンシ、自分の書き込みが見えない読み取り、クォーラムの配置 |
| [ch05-partitioning](crates/ch05-partitioning/) | 5.2.1、5.5、5.6、10.5 | キーの範囲とハッシュによる分割、Zipfの偏り、ホットキーの分割、期限に応じた受付、ノードを増やしたときのテール（一定間隔とポアソン到着） |
| [ch06-caching](crates/ch06-caching/) | 6.6 | LRU、LFU、FIFO、再挿入つきFIFO、SIEVEの置き換え方針 |
| [bookstore](crates/bookstore/) | 3.1、3.5、4.4.4、5.1、5.2.2、5.3.1、5.5.2、6.3.1、6.7、7.2、7.6、8.1、9.3.2、9.4.1、10.2.3、10.3.1、10.7、11.3、11.4.3 | オンライン書店のマイクロサービス：storefront、catalog、inventory、accounts、orders、order-processor、外部システムの代役（externals）、往復の遅延を挟む中継（delay-link）。段ごとの改善を機能とkustomizeのoverlayで切り替える。Dockerfile、kindの設定、測定のスクリプト |
| [bookstore-monolith](crates/bookstore-monolith/) | 3.5、10.1 | 同じ書店を1プロセスで作った版。組み込みSQLiteを非同期のハンドラから同期で呼ぶ（Listing 3.4の形）か、専用スレッドで呼ぶかを比べる |
| [loadgen](crates/loadgen/) | 2.5、2.6 | 書店への開ループの負荷：操作の混合、ポアソン到着、Zipfの人気、セール本への集中、送信遅れの大きい試行の取り直し |
| [shop](crates/shop/) | — | 最初の版（商品ページAPIだけ）。bookstoreに置き換えた |

## 書店アプリ（マイクロサービス）

サービスの分け方は本に合わせた。読み取りの多いカタログと書き込みの多い注文をDBごと分け（機能分割、5.3.1節）、チェックアウトは認証→在庫→決済→発送のサービスを順に呼ぶ（10.7.1節）。

| サービス | 持つもの |
| --- | --- |
| storefront | 利用者向けのAPI。他のサービスを呼んでページを組み立てる |
| catalog | 書籍・価格・レビュー（カタログ用PostgreSQL） |
| inventory | 在庫（注文用PostgreSQL） |
| accounts | 顧客。チェックアウトの最初に呼ぶ認証（注文用PostgreSQL） |
| orders | カートと注文（注文用PostgreSQL） |
| order-processor | `Pending`の注文を探して発送済みにする（5.1節） |
| externals | おすすめ（5ms、1%で200ms）、決済（20ms、1%で300ms）、発送（10ms）、配送日（15ms）の代役 |
| delay-link | 往復時間を足すTCPの中継。利用者とstorefrontの間に150ms（us-east-1の店と東京の客、3.1節）、各サービスとDBの間に1ms（別ホストのDB、3.5節） |

出発点は本の例が始まる状況をそのまま再現する。

- 商品ページは仕様・価格・在庫・レビュー全件・おすすめ・おすすめ5冊の要約を、1件ずつ順に10回呼ぶ（9.3.2節）。
- トップページは開くたびにordersが過去30日の注文を集計し、storefrontが書名を1冊ずつ取る（5.2.2節の分析を、注文を書き込む同じ表で行う）。
- チェックアウトは在庫を決済の前に読み、読んだ値から引いて書き戻すので、同時の購入で更新が消え、セール本（50冊）が売り越す（9.4.1節）。
- `orders`表には主キー以外の索引がない。order-processorは200msごとに`Pending`を走査し、1件ずつ更新する。
- 閲覧数はstorefrontの中の1つの`Mutex<HashMap>`で数える（8.1節）。

外部システムの遅延、セール本の在庫、注文の件数は、負荷がかかる大きさとして決めた値で、本にはない。

### 段の切り替え

改善は段ごとに積み上げる。コードの変更は`src/features.rs`の機能で、各サービスが環境変数`BOOKSTORE_STEP`を読み、その段までの機能を有効にする（`BOOKSTORE_OFF=parallel`のように名前を並べると、その機能だけ外せる）。配置の変更（DBをサービスのPodに入れる、東京に2つ目のリージョンを置く）はマニフェストで行う。`deploy/k8s/base`が段0で、`deploy/k8s/steps/<段>`がkustomizeのoverlayとして段の番号と配置を変える。

| 段 | 変更 | 節 |
| --- | --- | --- |
| 0 | 出発点 | — |
| 1 | 0に加えて、全サービスがスパンをクラスタ内のJaegerへ送る（この段だけ） | 10.7節 |
| 2a | 往復を減らす：本の情報を1回、おすすめ5冊の要約を1回で取る。注文の行を1文で入れる（`batch`） | 第3章 |
| 2b | 2aに加えて、カタログのDBをcatalogのPodに入れる（コロケーション） | 3.5節 |
| 3 | 東京にstorefrontと両DBの非同期レプリカを置く。カートとチェックアウトはバージニアへ転送する。チェックアウト直後の注文履歴は、レプリカがその注文のコミットまで再生するのを待つ（`read-your-writes`） | 第4章 |
| 3-lag | 3の注文用レプリカの適用を200ms遅らせる（`recovery_min_apply_delay`）。`3-lag-off`は`read-your-writes`を外す | 4.4.4節 |
| 5 | storefrontでカタログの情報を60秒、売れ筋を10秒キャッシュする（`cache`） | 第6章 |
| 6 | 注文の索引、カタログが持つレビューの要約（`indexes`、`review-summary`） | 第7章 |
| 7 | 閲覧数を本ごとのアトミックなカウンタで数え、順位は1秒ごとのスナップショットで出す（`lock-free-views`） | 第8章 |
| 8 | 独立した呼び出しを同時に行い、在庫を決済の前に条件付きの減算で確保する（`parallel`、`reserve-stock`） | 第9章 |
| 9 | 発送の依頼を注文処理エンジンに回し、おすすめをヘッジして50msで打ち切る（`defer-shipment`、`hedge-recommendations`） | 第10章 |
| 10 | 配送日を予測で返し、東京のカートを書き込みの完了前に返す（`predict-delivery`、`optimistic-cart`） | 第11章 |

段4（分割）は実装していない。機能分割は段0から、分析の集計を書き込みから離すのは段3で済んでおり、注文を複数のDBへ分けても1ノードのクラスタでは同じCPUを分け合うので効果を測れない。

kindで動かす（Docker互換の実行環境とkindが必要）。`measure.sh`は名前空間を作り直して段を配置し、クラスタ内のPodから300 req/sを15秒、乱数の種1〜3で3回かける。

```sh
docker build -f crates/bookstore/Dockerfile -t bookstore:dev .
kind create cluster --config crates/bookstore/deploy/kind.yaml --kubeconfig ~/.kube/kind-bookstore.yaml
export KUBECONFIG=~/.kube/kind-bookstore.yaml
kind load docker-image bookstore:dev --name bookstore
crates/bookstore/deploy/measure.sh 0     # 段0
crates/bookstore/deploy/measure.sh 3     # 段3
```

### 結果（Apple M4 Pro上のcolima・kind、p50、3回の中央の値）

| 段 | トップ | 商品 | カート | チェックアウト | 注文履歴 | 売り越し |
| --- | --- | --- | --- | --- | --- | --- |
| 0 | 177.0ms | 167.5ms | 151.7ms | 208.0ms | 153.7ms | 6〜10冊 |
| 2b | 164.7ms | 158.2ms | 151.7ms | 205.6ms | 153.6ms | 6〜13冊 |
| 3 | 25.3ms | 18.2ms | 151.8ms | 207.0ms | 13.7ms | 6〜10冊 |
| 5 | 10.2ms | 17.8ms | 151.8ms | 206.9ms | 13.7ms | 7〜11冊 |
| 6 | 10.2ms | 17.8ms | 151.8ms | 206.9ms | 11.5ms | 6〜11冊 |
| 8 | 10.2ms | 16.6ms | 151.8ms | 193.1ms | 11.5ms | 0冊 |
| 9 | 10.2ms | 16.6ms | 151.8ms | 193.2ms | 11.5ms | 0冊 |
| 10 | 10.2ms | 16.6ms | 10.2ms | 307.3ms | 11.5ms | 0冊 |

- 段2（往復を減らす、DBを同じPodに）は商品ページを5.6%しか縮めない。利用者との150msが残るため（3.1節）。段3で東京にレプリカを置くと、読み取りは150msの往復ごと消える。書き込み（カート、チェックアウト）は変わらない。
- 段3で、チェックアウト直後に東京のレプリカから注文履歴を読んでも、新しい注文を見落とさなかった。確認もWALと同じ140msの回線を通って戻るため。レプリカの適用を200ms遅らせると（`3-lag-off`）、見落としは100%になる。`read-your-writes`はレプリカがその注文のコミットまで再生するのを待ち、見落としを0にした代わりに、その読み取りのp50が13.7msから107.1msになった。
- 段9のヘッジで商品ページのp99.9は212msから28.4msになった。発送の依頼を後へ回してもチェックアウトは縮まない（段8から配送日の問い合わせと同時に走っており、待ち時間の経路にない）。
- 段10の楽観的なカートは、カートを10.2msにする代わりに、すぐチェックアウトする客を転送の完了まで待たせる（307.3ms）。カートからチェックアウトまで1秒置くと、チェックアウトは176.9ms。
- 段7（閲覧数のロック）は、数える時間を平均1.45µsから0.43µsにしたが、ページのレイテンシは変わらない。段1のトレースは計装の費用がp50で0.1〜0.3ms、根のスパンは利用者が見る時間の10〜28%しか映さない。


`postgres:18.6`はノードがレジストリから取得する（複数アーキテクチャのイメージは`kind load`で読み込めないことがある）。負荷生成器もクラスタの中で動かし、ホストとVMの間のポート転送を経由しない。`loadgen`は測定の前に`POST /admin/reset`で注文・カート・在庫を初期状態に戻し、終わったら`GET /admin/stats`でセール本の売り越し（`oversold`）と、注文から見た在庫とのずれ（`stock_drift`）を表示する。

`delay-link`は最初、Tokioのタイマーで待っていた。タイマーはミリ秒単位で動くので、往復1msのリンク越しの`SELECT 1`が中央値3.8ms（直接なら0.055ms）かかっていた。今の版はスレッドで眠り、最後の200µsをスピンして待つ（中央値1.109ms）。

## テストで確かめること

本の数値と仕組みを、時間に依存しない計算で確かめる。

- 洗濯の例（図1.2、1.3）：直列は90分・90分ごと、パイプラインは2回目以降120分・60分ごと。洗濯機が待たない場合はレイテンシが30分ずつ伸びる
- リトルの法則：1,000 req/s × 50 ms = 50。図2.2、2.3の待ち行列の長さ
- アムダールの法則：P = 0.3でN = 2、8、16のとき1.176、1.356、1.391。上限は1.429
- ファンアウト：p = 1%・N = 100で63.4%、p = 0.01%・N = 2,000で18.1%。過半数を待つ場合の確率
- 停止するサーバー：開ループは停止中の要求を記録し、閉ループは停止1回につき1件しか記録しない

## Lean と Quint で改善案を確かめる

### Lean で一括取得が速くなる条件を求める

『Latency』1.5節は帯域幅とレイテンシの違いを、3.1節は距離が往復時間（RTT）に与える影響を扱う。書店の段2aでは、おすすめ5冊の要約をまとめて取得する。この変更で省ける時間を、[Rust の回線モデル](crates/ch03-colocation/src/link.rs)と同じ前提で計算する。

同じ大きさのデータを `n ≥ 1` 件取得する。1件の転送時間を `t`、往復時間を `r` とすると、順番に取る時間は `n × (r + t)`、一括で取る時間は `r + n × t` になる。総転送量は同じで、省けるのは `(n − 1) × r`。一括処理に追加の待ち時間があっても、それがこの値より小さければ速くなる。[Lean の証明](formal/RoundTrips.lean)は、同じ単位の非負整数で表したすべての時間と件数について、この条件が必要十分であることを確認する。

`round_trips` で接続確立後のループバック通信に遅延と帯域制限を加え、20件の取得を各条件で1回測った（Apple M3、macOS 27.0）。RTTが長い条件では19往復の削減が効く。RTTが短く帯域が狭い条件では、まとめても約4秒の転送が残る。

| RTT・帯域・1件のサイズ | 省ける時間（モデル） | 逐次取得（実測） | 一括取得（実測） |
| --- | ---: | ---: | ---: |
| 100 ms・10 Mbit/s・10,000 B | 1,900 ms | 2,169 ms | 270.40 ms |
| 1 ms・1 Mbit/s・25,000 B | 19 ms | 4,043 ms | 4,028 ms |

```sh
lean +leanprover/lean4:v4.36.0 formal/RoundTrips.lean
cargo run --release -p ch03-colocation --bin round_trips
```

最初のコマンドは elan 経由で実行する。証明の対象は固定RTT・固定転送量の式で、OSのスケジューリングや書店のDB処理時間は実測に委ねる。

### Quint で同時購入時の売り越しを再現する

9.4.1節の「更新の消失」を、書店でセール本の最後の1冊を2人が買う場面に当てはめる。[在庫モデル](formal/inventory.qnt)では各人が1冊ずつ注文し、決済と注文作成は成功すると仮定する。確認する条件は「残数が0以上で、残数と販売数の合計が初期在庫の1冊に一致する」。書店の負荷試験では、この合計のずれが `stock_drift` に現れる。

- **段0の読み取りと書き戻し**では、AとBがともに残り1冊を読み、各自が決済後に0を書き戻す。Quint は4遷移で「残数0・販売2」の反例を見つける。残数だけを監視すると見落とす。
- **段8の条件付き減算**では、[在庫サービス](crates/bookstore/src/inventory.rs)が残数の確認と減算を1つの `UPDATE` で行う。先に確保した1人だけが決済に進む。Quint で同じ2人・最大4遷移の全順序を調べると、どの順序でも条件を満たした。このモデルでは各人が1回試した時点で処理が終わる。

```sh
quint test formal/inventory.qnt
quint verify formal/inventory.qnt --step baseline --invariant conserved --max-steps 4
quint verify formal/inventory.qnt --invariant conserved --max-steps 4
```

Quint 0.35.0、Apalache 0.62.4、Java 21で確認した。2番目のコマンドは段0の反例を表示して終了コード1を返し、3番目は段8で成功する。モデルは競合する購入の順序を扱う。決済失敗後の在庫の返却や、実際の応答時間は検証範囲の外にある。書店全体の負荷で観測したレイテンシと売り越し件数は上の段別の結果に載せた。

### 人気商品への負荷を分散するか、期限を過ぎる要求を断るか

第5章の `skew` に、10.5.2〜10.5.3節が扱う「どれだけ待ち行列に入れるか」という判断を加えた。8つのパーティションが各1,000件/秒を処理でき、全体の到着率は5,000件/秒。平均負荷は62.5%でも、人気商品を担当するパーティションに短時間で要求が集中すると、10 ms の期限を越える。そこで、人気上位10商品を各8個のサブキーに分散する対策と、期限内に終えられる要求だけを受け付ける対策を組み合わせる。

下表は同じ20万件の商品キーとポアソン到着時刻を使ったシミュレーション結果（seed 6）。1件の処理時間は1 ms、拒否は到着時に即決し、クライアントは再送しない。期限内・期限超過・拒否の合計が各行20万件になる。p99の母数は完了した要求だけである。

| 商品の配置 | 受付 | 10 ms 以内に完了 | 期限超過で完了 | 拒否 | 完了した要求のp99 |
| --- | --- | ---: | ---: | ---: | ---: |
| 商品キーをハッシュ | 全件 | 195,181 | 4,819 | 0 | 14.63 ms |
| 商品キーをハッシュ | 期限内のみ | 199,422 | 0 | 578 | 8.64 ms |
| 人気上位10商品を分散 | 全件 | 199,959 | 41 | 0 | 5.95 ms |
| 人気上位10商品を分散 | 期限内のみ | 199,980 | 0 | 20 | 5.91 ms |

この条件では、人気商品を分散するだけで拒否を出さずに期限超過を4,819件から41件に減らせる。分散後に受付を制限すると20件を断る代わりに、さらに21件が間に合う。期限を5 ms に縮めると、同じ分散・同じ到着列でも拒否は1,736件に増える。分散は処理を別々のパーティションに振り分けられる操作で使える。単一の在庫残数を複数のサブキーに分けた場合の整合性や、結果を再集計する費用はここに含めていない。

**Lean で、受付条件が後続の要求を救える理由を確かめる。** 各パーティションは先着順に処理する。到着時刻を `a`、次に空く時刻を `f`、処理時間を `s` とすると完了時刻は `max(f, a) + s`。これが `a + 期限までの時間` 以下なら予約し、超えれば `f` を進めずに断る。任意の長さの要求列について、ここまで受け付けた仕事が終わる時刻は全件受付の場合より遅くならない。したがって、全件受付で間に合った個々の要求は、受付制限を入れても間に合う。処理時間が受付時に分かるという前提があり、見積もりを超える実サービスで同じ期限を保証するには、その誤差も扱う必要がある。[Lean の証明](formal/Admission.lean)・[Rust の受付処理と回帰テスト](crates/ch05-partitioning/src/queues.rs)

**Quint で、並行実装に必要な条件を見つける。** すでに1 ms の仕事があり、時刻0に処理時間1 ms、期限2 ms の要求が2件届く。両者が先に空きを調べると、どちらも「2 ms で終わる」と判断できる。その後で順に予約すると、後の1件は3 ms まで終わらない。Quint はこの4遷移を反例として返す。判定と予約を1操作にした版では同じ2件の全順序で期限を守った。Rust のシミュレーションでは各パーティションの `free_at` を1回の可変借用で判定・更新する。並行サーバーに移す場合も、この2操作を同じロック内で行うか、パーティションごとに1つのタスクが予約を引き受ける必要がある。[Quint のモデルと反例テスト](formal/admission.qnt)

```sh
cargo run --release -p ch05-partitioning --bin skew -- --budget-ms 10 --seed 6
cargo run --release -p ch05-partitioning --bin skew -- --budget-ms 5 --seed 6
lean +leanprover/lean4:v4.36.0 formal/Admission.lean
quint test formal/admission.qnt
quint verify formal/admission.qnt --step splitCheck --invariant onTime --max-steps 4  # 反例で終了コード1
quint verify formal/admission.qnt --invariant onTime --max-steps 4
```

### 反例から、受付方式を見直す条件を発見する

上の `skew` はすべての要求を1 msで処理する。実際に短い要求と長い要求が混ざるとどうなるか。ここでは「間に合う要求を先着順にすべて受け付ければ、期限内の完了件数も最多になる」という仮説を調べる。1つの空のパーティションに全件が時刻0に到着し、共通の期限は2 ms。入力列の順序を保ち、1件ずつ処理する。

| | 何を指定するか | 何が見つかったか |
| --- | --- | --- |
| Lean | 各要求の処理時間を1または2 msとして、短い入力列から順に列挙する。各列について、先着順の完了件数と、各要求を採る・見送る両方を試して得た最大件数を比べる。 | `firstGap 3 2` が `some [2, 1, 1]` を返す。長さ2以下では反例がない。 |
| Quint | 1回の遷移で1件提示する。処理時間と比較相手の受付判断を非決定的に選び、同じ要求を両方式に渡す。「先着順の件数 ≥ 比較相手の件数」を不変条件として検査する。 | 深さ2では成立し、深さ3で破れる。反例の各状態を読むと、比較相手が**最初の1件を見送った**ことまで分かる。 |

見つかった列では、先着順は最初の2 ms の要求を完了して残り2件を断る。最初を見送ると、1 ms の要求が2件とも完了する。どちらも期限を守るが、完了件数は1対2になる。Rust の `admit` に同じ列を渡して両方の結果を再現した。比較相手は可能な選択をすべて試すため、将来の到着を知らないサーバーが常に正しく見送れることまでは示していない。[Rust の再現テスト](crates/ch05-partitioning/src/queues.rs)

反例を踏まえて「すべての要求の処理時間が1なら」と仮説を絞ると、同時到着する任意の件数 `n` と自然数の期限 `b` について、先着順と可能な最大完了件数がともに `min(n, b)` になることを Lean の `uniformCounts` で証明できる。これを実サービスの調査に使うなら、同じキューで**長い要求を受け付けた直後に、短い要求が何件期限を逃すか**を見るとよい。モデルで得た反例が実際のトレースにも現れるかを確かめられる。[Lean の探索と証明](formal/Admission.lean)・[Quint の探索モデル](formal/admission_count.qnt)

```sh
lean +leanprover/lean4:v4.36.0 formal/Admission.lean
quint verify formal/admission_count.qnt --invariant mostCompleted --max-steps 2
quint verify formal/admission_count.qnt --invariant mostCompleted --max-steps 3  # 反例で終了コード1
quint verify formal/admission_count.qnt --step uniform --invariant onTime,mostCompleted --max-steps 8
cargo test -p ch05-partitioning --lib a_long_job_can_displace_two_short_jobs
```

## 実験

このディレクトリから実行する。測定値はマシン・OS・電源設定・優先度で変わる。

```sh
cargo run --release -p ch01-basics --bin memory_hierarchy
cargo run --release -p ch01-basics --bin memory_hierarchy -- --order sequential
cargo run --release -p ch01-basics --bin wakeup -- --samples 2000 --interval-us 1000
cargo run -p ch01-basics --bin laundry

cargo run --release -p ch02-modeling --bin little
cargo run --release -p ch02-modeling --bin amdahl
cargo run --release -p ch02-modeling --bin fanout
cargo run --release -p ch02-modeling --bin coordinated_omission
cargo run --release -p ch02-modeling --bin coordinated_omission -- --stall-ms 0 --duration-ms 2000 --interval-ms 10
cargo run --release -p ch02-modeling --bin long_tasks
cargo run --release -p ch02-modeling --bin rtt -- --samples 200 --interval-ms 10
cargo run --release -p ch02-modeling --bin rtt -- --target example.com:443 --samples 100 --out rtt.csv
cargo run --release -p ch02-modeling --bin rtt -- --input rtt.csv
```

`coordinated_omission`の出力例（Apple M3、macOS 27.0）:

```text
measurement                        p50       p90       p99     p99.9       max       n
closed loop (raw)             253.50µs  275.54µs  298.75µs  352.67µs  210.29ms   15284
closed loop + record_correct  262.00µs  108.35ms  196.61ms  207.87ms  210.30ms   19357
open loop                     398.04µs  103.61ms  191.78ms  201.59ms  201.59ms     500
open loop, drop > 100.00ms    384.75µs   12.66ms   91.00ms   95.99ms   95.99ms     447
open loop: generator lag         209ns     375ns   29.00µs  100.62µs  100.62µs     500
```

開ループのレイテンシは予定した送信時刻から数える。`generator lag`は実際の送信時刻と予定時刻の差で、ここが大きいと負荷生成器の遅れがレイテンシに混ざる。`closed loop + record_correct`の件数には、補正で足した実在しない要求が含まれる。補正の間隔には閉ループのp50を使っているので、開ループとは別の到着の仮定になる。

`long_tasks`は停止の割合を20%に保ったまま、停止を200ms・100ms・50ms・20msと短くする。手元では開ループのp99が196ms・102ms・54ms・26msと停止の長さに沿って縮み、閉ループのp99はどの形でも0.31ms前後だった。

`rtt`はICMPの代わりにTCPの接続確立（SYN→SYN-ACK）を測る。`--target`がなければ、プロセス内で起動したループバックのリスナーへ接続する。タイムアウトした試行は分布に含めず、件数を別に表示する。

## 確認方法と環境

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets
cargo test --workspace --doc
```

`stall_server`のテストはループバックで実際に通信し、`pace`のテストは10msの予定時刻からの遅れを測る。どちらも負荷の高いマシンでは失敗し得る。

確認した環境はApple M3（高性能コア4、高効率コア4）、macOS 27.0、Rust 1.100.1、Edition 2024。主な依存はtokio 1.54.1、hdrhistogram 7.6.0、rand 0.9.5、libc 0.2。`wakeup`の`getrusage`呼び出しにlibcを使う。MSRVは確認していない。

書店のマイクロサービスは、Apple M4 Pro（macOS 15.7.7）上のcolima（Virtualization.Framework、Docker 29.5.2）とkind v0.33.0で、イメージ`rust:1.100-bookworm`・`debian:bookworm-slim`・`postgres:18.6`を使って確認した。kindのノードはLinux arm64。主な依存はaxum 0.8.9、reqwest 0.13.5、tokio-postgres 0.7.18、deadpool-postgres 0.14.2。
