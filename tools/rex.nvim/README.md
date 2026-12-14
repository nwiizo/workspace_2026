# rex.nvim

Rex のペインで開いた Neovim から、隣に端末を作り、同じセッションの別のペインへ移動できます。編集中のコードを人やエージェントに示したいときは、行を選んで送信先を指定すると、その端末の入力欄にファイル名と行番号が入ります。

## 導入

Neovim 0.11 以降と、起動済みの Rex を使います。動作確認した組み合わせは macOS、Neovim 0.12.7、Rex 1.0.1（API revision 31）です。lazy.nvim でこのワークスペースのチェックアウトを使う場合は、次の指定をプラグイン一覧に追加します。

```lua
{
  dir = vim.fn.expand("~/ghq/github.com/nwiizo/workspace_2026/tools/rex.nvim"),
  cmd = { "RexSplit", "RexFocus", "RexReference" },
}
```

Rex の端末で普段どおり `nvim` を起動してください。コマンドは `setup()` なしで使えます。CLI は Rex が渡す `REX_BIN_DIR` 内の `rex`、次に `PATH` 上の `rex` の順に探します。実行ファイルや接続先を指定する場合は、次のように設定します。lazy.nvim では同じテーブルを `opts` に渡せます（`main = "rex"`）。

```lua
require("rex").setup({
  bin = "/path/to/rex",
  -- server = "unix:///path/to/server.sock",
})
```

## 操作

| コマンド | 動作 |
| --- | --- |
| `:RexSplit [right\|below\|left\|above]` | Neovim のある Rex ペインを分割し、Neovim のカレントディレクトリで端末を開く。既定は右。 |
| `:RexFocus` | 同じセッションに配置されている別のペインを選んでフォーカスする。別タブのペインも対象。 |
| `:RexReference` | 入力先の端末を選び、現在のファイルの絶対パスとカーソル行を貼り付ける。 |
| `:'<,'>RexReference` | Visual 選択の開始行と終了行を使う。例は `/work/app.lua:12-18`。 |

たとえば `:RexSplit right` で開いた端末でエージェントを起動し、Neovim に戻って対象行を選び、`:RexReference` を実行します。入力先で説明を足し、自分で Enter を押して送信できます。参照で渡すのはパスと行番号だけです。未保存の編集内容は受け手のファイルに反映されません。

選択画面にはラベルと ID の末尾を表示します。同じラベルの端末が複数あれば、Rex で用途に合わせてラベルを付けられます。選択 UI には `vim.ui.select` を使うので、普段の picker 設定が適用されます。

## アーキテクチャをどう選んだか

判断を分けるのは、**Neovim を閉じたあとにも何を残したいか**と、**Neovim のウィンドウと Rex のペインを一対一に対応させたいか**です。

| 方式 | 成立させたい操作 | 状態の持ち主と保守する境界 |
| --- | --- | --- |
| emretuna/rex-nvim | Rex からサイドバーを隠し、同じバッファ・カーソルで再表示する | Rex ウィンドウごとに headless Neovim が残り、表示用ペインが remote UI として接続する。再表示にはソケット、生存確認、ペインの再配置、親ウィンドウ終了時の後始末が関わる。 |
| alexrlocke/neorex | Neovim の `:vsplit` で本物の Rex ペインを開き、複数ペインでバッファや LSP を共有する | 一つの Neovim が編集状態を持つ。Zig のフロントエンドが Neovim の描画イベントと Rex のレイアウトを突き合わせ、入力、フォーカス、フロート、再描画を扱う。 |
| この rex.nvim | 普段の Neovim から端末を開き、任意のペインへ移動し、コードの場所を伝える | バッファ・選択範囲・picker は Neovim が持つ。セッション・タブ・端末プロセス・配置は Rex が持つ。明示的な操作ごとに短命の CLI プロセスが両者をつなぐ。 |

比較に使った実装は、サイドバーの detach・再接続を扱う [rex-nvim の sidebar.lua](https://github.com/emretuna/rex-nvim/blob/a3bbb29ecc6aa6cc45ae9d7f17c631dfb3bfa81f/rex/sidebar.lua) と、描画・入力・ペインの対応を管理する [neorex の Daemon.zig](https://github.com/alexrlocke/neorex/blob/d2fc39eb32fbd14bb386c8e6743c9ce22b912d21/src/daemon/Daemon.zig) です。

### Rex Server API との対応

一覧・移動・分割は Rex CLI に任せます。CLI がセッション指定や分割方向を解決するので、Lua 側でレイアウトを組み立てる必要がありません。貼り付けでは入力イベントの種類を指定するため、CLI 経由で `block.event` を直接呼びます。各メソッドの引数と動作は公式リファレンスで確認できます。[Server API Methods](https://www.superlogical.com/rex/docs/reference/api)

| 操作 | 対応する API | rex.nvim が使う仕様 |
| --- | --- | --- |
| ペインの候補を取得 | `session.list_blocks` | 一覧には画面から切り離したブロックも含まれる。`placement` が `placed` のものだけを候補にする。 |
| 選んだペインに移動 | `session.focus_block` | 対象の `block_id` を指定すると、そのブロックを含むウィンドウもアクティブになる。タブの切り替えを別途要求する必要はない。 |
| 編集中のペインを分割 | `session.new_split` | CLI の `-b` で起点を明示する。右分割は API の `horizontal` / `after`、下分割は `vertical` / `after` に対応する。 |
| ファイル参照を貼り付け | `block.event` | `event.type = "paste"` と `payload.text` を送る。端末アプリによっては改行が入力確定になるため、パスに改行などの制御文字があれば送らず、参照は一行に限る。 |

API の `session_id` は所属セッションの ID です。プラグインが CLI の `-s` に渡すのは起点の `REX_BLOCK` で、所属セッションの解決は CLI が担います。接続先のバージョンで引数や応答を調べるには、たとえば `rex api describe session.new_split --json` を実行します。[Server API の調べ方](https://www.superlogical.com/rex/docs/automate/server-api)

### ペインを選んでから貼り付けるまで

1. [plugin/rex.lua](plugin/rex.lua) が Ex コマンドを登録します。呼び出された時点で Lua モジュールを読み込みます。
2. [lua/rex/init.lua](lua/rex/init.lua) が対象ファイルと行範囲を確定します。picker を開いた後にバッファを切り替えても、最初に指定した参照が届きます。
3. [lua/rex/client.lua](lua/rex/client.lua) が操作開始時の接続先と `REX_BLOCK` を保持し、`vim.system` で CLI を非同期実行します。`rex block ls -s <起点のblock ID> --json` で所属セッションの最新の一覧を取得します。自分自身と未配置のペインを除き、貼り付けでは端末だけを候補にします。
4. 選んだペインの完全な ID を使い、`block.event` の `paste` イベントを送ります。パスは JSON の標準入力で渡すため、空白や `$` もそのまま届きます。操作中に対象が閉じた場合はエラーを表示します。分割や貼り付けの自動再試行は、成功応答だけが失われたときに二重操作になるため行いません。

この構成では picker を開くたびに CLI の起動と一覧取得が一度発生します。その代わり、Neovim の起動時に Rex へ接続する処理や、再接続後に古いキャッシュを直す処理は不要です。Neovim の通常の `:split` と `:vsplit` はエディタ内で完結し、Rex の配置を変える入口は `:RexSplit` です。

常時表示するペイン一覧が必要になったら、まず更新頻度と一覧取得の待ち時間を測り、`rex events` の購読と切断後の一覧再取得を検討できます。サイドバーを閉じても未保存の編集を残すことが要件になれば、プロセスを誰が終了できるかまで設計が必要です。すべての Neovim ウィンドウを Rex ペインにする場合は描画・入力の所有者も変わるため、neorex 型のフロントエンドが候補になります。

## 検証

このディレクトリで実行します。Rex CLI が `PATH` にない場合は、`REX_TEST_BIN` に実行ファイルの絶対パスを指定してください。

```sh
nvim --headless -u NONE -i NONE -l tests/live.lua
```

[統合テスト](tests/live.lua) は一時ホームと専用の Unix ソケットで Rex サーバーを起動し、二つのセッションを作ります。実際の Ex コマンドから分割、候補の範囲、キャンセル、フォーカス移動、行範囲の貼り付けと Enter の区別、選択中に対象が閉じた場合の通知を確認します。picker の選択だけを自動化しています。
