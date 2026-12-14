---
marp: true
size: 16:9
style: |
  section { background: #0f1c2b; color: #eef6fa; font-family: "Hiragino Sans", sans-serif; padding: 55px 64px; justify-content: flex-start; }
  .bar { display:flex; justify-content:space-between; border-bottom:1px solid #516678; padding-bottom:15px; color:#a1dccf; font: 19px Menlo, "Hiragino Sans", sans-serif; }
  h1 { color:#ffffff; font-size:46px; margin:27px 0 18px; letter-spacing:-.025em; }
  .source { font:18px Menlo, "Hiragino Sans", sans-serif; color:#acc3d4; margin-bottom:9px; }
  pre { box-sizing:border-box; background:#192d40; color:#faf2c6; padding:12px 20px; border:0; border-left:4px solid #edc77f; border-radius:0; font:22px/1.35 Menlo, monospace; min-height:146px; margin:0; box-shadow:none; }
  .row { display:flex; align-items:stretch; gap:15px; margin-top:30px; }
  .card { flex:1; background:#203547; border-top:3px solid #7ddac2; padding:17px; }
  .kind { color:#96dac8; font-size:18px; }
  .value { font: bold 23px/1.4 Menlo, monospace; margin:9px 0; white-space:nowrap; }
  .note { color:#d5e1e8; font-size:18px; }
  .explain { margin-top:26px; font-size:24px; line-height:1.55; }
---

<div class="bar"><span>RUST TYPE FLOW　/　cargo boundary</span><span>01　呼び出し元</span></div>

# CLI は引数を整えてから解析する

<div class="source">cargo-boundary/src/main.rs · normalized_args</div>
<pre>design_gate_core::absorb_cargo_subcommand(env::args(), "boundary")</pre>

<div class="row"><div class="card"><div class="kind">プロセス引数</div><div class="value">./cargo-boundary</div><div class="note">argv[0] · 実行名</div></div><div class="card"><div class="kind">プロセス引数</div><div class="value">boundary</div><div class="note">argv[1] · サブコマンド</div></div><div class="card"><div class="kind">プロセス引数</div><div class="value">--json</div><div class="note">argv[2] · オプション</div></div></div>

<div class="explain">この実行例では、2 番目の boundary を取り除き、残りを CLI のパーサーに渡す。</div>

---

<div class="bar"><span>RUST TYPE FLOW　/　cargo boundary</span><span>02　関数の入口</span></div>

# 引数を読む側と、比較する側

<div class="source">design-gate-core/src/cli.rs · absorb_cargo_subcommand</div>
<pre>pub fn absorb_cargo_subcommand&lt;I&gt;(args: I, subcommand: &amp;str) -&gt; Vec&lt;String&gt;
where
    I: IntoIterator&lt;Item = String&gt;,</pre>

<div class="row"><div class="card"><div class="kind">入力 ①</div><div class="value">args: I</div><div class="note">今回は env::Args</div></div><div class="card"><div class="kind">入力 ②</div><div class="value">subcommand: &amp;str</div><div class="note">比較用の文字列を参照</div></div><div class="card"><div class="kind">戻り値</div><div class="value">Vec&lt;String&gt;</div><div class="note">残した文字列を所有</div></div></div>

<div class="explain">Item = String を読むと、ループが各引数を所有することが、関数の入口で分かる。</div>

---

<div class="bar"><span>RUST TYPE FLOW　/　cargo boundary</span><span>03　ループの入口</span></div>

# 引数を一つずつ取り出す

<div class="source">design-gate-core/src/cli.rs · 8–9 行</div>
<pre>let mut cleaned = Vec::new();
for (idx, arg) in args.into_iter().enumerate() {</pre>

<div class="row"><div class="card"><div class="kind">取り出し元</div><div class="value">args.into_iter()</div><div class="note">要素は String</div></div><div class="card"><div class="kind">番号を付ける</div><div class="value">enumerate()</div><div class="note">(usize, String)</div></div><div class="card"><div class="kind">今回の所有者</div><div class="value">arg: String</div><div class="note">最初は実行名が入る</div></div></div>

<div class="explain">idx が 0 の実行名は条件を通過し、cleaned の先頭に入る。次は idx が 1 の引数。</div>

---

<div class="bar"><span>RUST TYPE FLOW　/　cargo boundary</span><span>04　idx = 1   /   boundary</span></div>

# 比較は借用、continue で破棄

<div class="source">design-gate-core/src/cli.rs · 10–12 行</div>
<pre>if idx == 1 &amp;&amp; arg == subcommand {
    continue;
}</pre>

<div class="row"><div class="card"><div class="kind">比較前</div><div class="value">arg: String</div><div class="note">値は "boundary"</div></div><div class="card"><div class="kind">比較中</div><div class="value">arg == subcommand</div><div class="note">比較は両辺を借用</div></div><div class="card"><div class="kind">この周回の終わり</div><div class="value">drop(arg)</div><div class="note">スコープを抜けて自動で破棄</div></div></div>

<div class="explain">比較のあとも所有者は arg。continue で push を飛ばすので、この String はここで寿命を終える。</div>

---

<div class="bar"><span>RUST TYPE FLOW　/　cargo boundary</span><span>05　idx = 2   /   --json</span></div>

# push で所有者が変わる

<div class="source">design-gate-core/src/cli.rs · 10–13 行</div>
<pre>if idx == 1 &amp;&amp; arg == subcommand {
    continue;
}
cleaned.push(arg);</pre>

<div class="row"><div class="card"><div class="kind">呼ぶ前</div><div class="value">arg: String</div><div class="note">値は "--json"</div></div><div class="card"><div class="kind">呼び出し</div><div class="value">push(arg)</div><div class="note">String を値で渡す</div></div><div class="card"><div class="kind">呼んだあと</div><div class="value">cleaned[1]</div><div class="note">Vec が要素を所有</div></div></div>

<div class="explain">idx == 1 が偽なので文字列比較は省略される。push は文字列本体を複製せず、所有権を移す。</div>

---

<div class="bar"><span>RUST TYPE FLOW　/　cargo boundary</span><span>06　呼び出し元へ</span></div>

# 残った引数を Vec ごと返す

<div class="source">design-gate-core/src/cli.rs → cargo-boundary/src/main.rs</div>
<pre>cleaned</pre>

<div class="row"><div class="card"><div class="kind">関数の末尾</div><div class="value">cleaned</div><div class="note">Vec&lt;String&gt; を返す</div></div><div class="card"><div class="kind">呼び出し元</div><div class="value">normalized_args()</div><div class="note">同じ Vec を返す</div></div><div class="card"><div class="kind">利用側</div><div class="value">Cli::parse_from(…)</div><div class="note">引数の解析へ</div></div></div>

<div class="explain">実行で確認した戻り値は ["./cargo-boundary", "--json"]。比較に使った "boundary" は含まれない。</div>
