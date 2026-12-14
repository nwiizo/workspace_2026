# herdr-app.nvim

Neovim の分割ウィンドウで、Herdr デスクトップアプリのスペース、タブ、端末の状態を確認できます。Herdr のウィンドウは開いたまま、Neovim から読み取ります。

## 導入

Neovim 0.10 以降と、`herdr-app ls`、`herdr-app status` に対応する Herdr デスクトップアプリが必要です。lazy.nvim を使う場合は、プラグイン一覧にこのチェックアウトを追加します。

```lua
{
  dir = vim.fn.expand("~/ghq/github.com/nwiizo/workspace_2026/tools/herdr-app.nvim"),
  cmd = "HerdrApp",
}
```

Neovim の `PATH` に `herdr-app` がない場合は、`init.lua` で実行ファイルを指定できます。

```lua
vim.g.herdr_app_cmd = vim.fn.expand("~/.local/bin/herdr-app")
```

## 使い方

| 操作 | 表示・動作 |
| --- | --- |
| `:HerdrApp` または `:HerdrApp ls` | スペースごとにタブと端末を表示。選択中のスペースとタブには `*` が付きます。 |
| `:HerdrApp status` | レイアウト、フォーカス中のペイン、オーバーレイ、エラーなど、開いているウィンドウの状態を表示します。 |
| `r` | 表示中の情報を再取得します。 |
| `q` | 表示を閉じて編集に戻ります。 |

一覧では端末ごとに端末 ID、ペイン ID、アプリ、名前、状態を表示します。値がない項目は省略します。アプリを閉じている場合は接続エラーが表示されるので、Herdr を開いてから `r` を押してください。

## テスト

このディレクトリで次のコマンドを実行します。テストはサンプルの応答を使うため、Herdr の起動は不要です。

```sh
nvim --headless -u NONE -i NONE -l tests/viewer.lua
```
