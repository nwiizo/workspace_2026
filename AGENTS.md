# workspace_2026 の作業ガイド

このリポジトリには独立したプロジェクトが集まっている。作業を始めるときは、対象までの各ディレクトリにある `AGENTS.md` と `CLAUDE.md` を確認する。起動方法や検証に必要なサービスは、対象プロジェクトの README と設定ファイルで確かめる。

| 作業場所 | 用途と入口 |
| --- | --- |
| [samples/](samples/README.md) | 実験とサンプル。個々のテーマの実装と再現手順を置く。 |
| [tools/](tools/CLAUDE.md) | 再利用するツールと検証コード。サンプルから移すときは、何を継続して保守するかを PR に書く。 |
| [infrastructure/](infrastructure/README.md) | インフラの検証環境。構築と動作確認は各プロジェクトの手順に従う。 |
| [contests/](contests/README.md) | 競技プログラミングや CTF などの課題と解答。 |
| [blogs/](blogs/README.md) | 記事の執筆と編集。原稿や作業記録の置き場所は配下の指示に従う。 |

## 実装と検証

結果を左右する前提があれば、既存のコードと設定で確かめる。複数の解釈が残る場合は、実装前に利用者へ確認する。複数段階の変更では、各段階でどの動作を確かめるかを決める。新機能には利用者から見た動作のテストを、再現できる不具合には回帰テストを加える。

- **Rust** は対象の crate または Cargo workspace のルートで次の検査を実行する。公開する feature は Cargo.toml に明記する。本番コードの失敗は `Result` で返し、独自のエラー型には `thiserror` を使う。`.unwrap()` は本番コードで使わない。

  ```sh
  rtk proxy cargo fmt --all --check
  rtk proxy cargo clippy --workspace --all-targets --all-features -- -D warnings
  rtk proxy cargo test --workspace --all-targets
  ```

  ライブラリを含む場合は、ドキュメント内のコード例も `rtk proxy cargo test --workspace --doc` で検証する。

- **Go** は対象モジュールで変更ファイルに `gofmt` をかけ、`golangci-lint run` と `go test -race ./...` を実行する。
- **TypeScript** は対象のロックファイルでパッケージマネージャーを確認し、`package.json` に定義された lint・型検査・テストを実行する。コンポーネントは PascalCase、フックは camelCase とし、ファイル名は周囲の規則に合わせる。
- **Python** は uv と Ruff・pytest を採用するプロジェクトで `uv run --frozen ruff format --check .`、`uv run --frozen ruff check .`、`uv run --frozen pytest` を実行する。
- **シェルと Docker** はスクリプトの shebang に合わせて書き、呼び出し方が分かる使用例を添える。追加サービスは対象プロジェクトの Compose ファイルに定義し、新しい環境変数は同じプロジェクトの README に記載する。

[DONADONA](samples/ory-hydra-rust/CLAUDE.md) のフロントエンド変更では、`frontend/` で `npm run lint` を実行し、ローカル環境でログインからコールバック後の画面まで確認する。OAuth/OIDC の変更では、同ガイドのフローに沿って ID トークンの claims も確かめる。

## 差分と提出

- 既存の実装や文書を更新し、差分が依頼の範囲に収まることを確認する。文書だけを変更した場合は、相対リンク、参照先のファイル、記載したコマンドと設定の整合を確認する。
- 開発には作業ブランチを使う。コミットと push は依頼があるときに行い、コミット名は `feat(対象): …` や `fix(対象): …` などの Conventional Commits に従う。
- PR には対象プロジェクト、変更した動作、検証コマンドと結果を書く。UI の変更は画面、API の変更はリクエスト例で示す。認証失敗を報告するときは、認証情報を除いた該当箇所だけを抜粋する。API キー、トークン、生のログは Git の外で扱う。
