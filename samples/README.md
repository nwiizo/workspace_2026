# samples/

The laboratory. Expect explosions.

## Projects

| Directory | Description | Tech |
|-----------|-------------|------|
| [practice-not-adding](./practice-not-adding/) | 「足さない練習」学生向けワークショップの配布資料・進行ガイドを作るプロンプト | Markdown |
| [ory-hydra-rust](./ory-hydra-rust/) | DONADONA - Gamified engineer assignment platform with OAuth2/OIDC | Rust, Axum, Next.js, Ory Hydra |
| [ory-hydra-verification](./ory-hydra-verification/) | Minimal OAuth2/OIDC flow verification (Login/Consent Provider) | Rust, Axum, Ory Hydra |
| [ory-kratos-verification](./ory-kratos-verification/) | Identity management verification with Ory Kratos | Docker, Ory Kratos, Hydra |
| [ory-keto-verification](./ory-keto-verification/) | Authorization (Zanzibar) verification with Ory Keto | Docker, Ory Keto |
| [cargo-mutants-sample](./cargo-mutants-sample/) | Mutation testing experiments | Rust, cargo-mutants |
| [rust-formal-verification](./rust-formal-verification/) | Rust formal verification tool evaluation with executable examples | Rust, Kani, Creusot, Prusti, Verus, Flux, Lean, Anneal |
| [live-seat-booking](./live-seat-booking/) | ライブの最後の1席をめぐる仮予約・遅い入金・返金を扱う予約API | Rust, Axum, SQLite, Kani |
| [stock-count-format](./stock-count-format/) | 棚卸し端末の新旧保存形式とロールバック時の読み書き | Rust, Kani |
| [thirty-seconds-silence](./thirty-seconds-silence/) | Blog sample code: hypothesis-driven problem solving | Python |
| [tauri](./tauri/) | Hibi - local-only Markdown diary, one file per day | Rust, Tauri 2, TypeScript, Vite |
| [topcoat](./topcoat/) | Tatami Log - BJJ training notes; Topcoat 0.5 full-stack verification | Rust, Topcoat, Toasty, SQLite |
| [souther-style-rust](./souther-style-rust/) | Souther-style business model guarantees built with Rust types | Rust, nutype, strum, cargo-mutants, Kani |
| [fundamentals-of-software-rust](./fundamentals-of-software-rust/) | Executable Rust exercises for Fundamentals of Software Engineering (pricing, composition, orders, transactions, configuration) | Rust, rusqlite (SQLite), thiserror |
| [latency-in-rust](./latency-in-rust/) | Latency（Pekka Enberg）の主張を実測で確かめる：リトル・アムダールの法則、ファンアウト、協調的省略、メモリ階層、コロケーション、OpenTelemetryのヒストグラムとサンプリング | Rust, Tokio, HdrHistogram, SQLite, OpenTelemetry |
| [relax-jit](./relax-jit/) | Relax (Rust JIT and live compiler) compared with common Rust build speedups (Cargo book settings, opt-level, linkers, sccache, nextest): edit-run, clean builds, tests, live patching, a value mismatch | Rust, Relax, Cargo, Cranelift, mold, wild |
| [rust-domain-driven-transformation](./rust-domain-driven-transformation/) | Domain-Driven Transformation: split cinema planning and reservations while preserving the old API and existing data | Rust, thiserror |
| [mysql-pool-lab](./mysql-pool-lab/) | 接続の再作成、更新のタイムアウト、再送とトランザクションをログ・メトリクス・トレースで検証 | Rust, MySQL, Grafana, HAProxy |

## Highlights

### ory-hydra-rust (DONADONA)

Full-stack SaaS platform demonstrating:
- Multi-tenant architecture with per-tenant database schemas
- OAuth2/OIDC authentication via Ory Hydra
- Game mechanics: levels, XP, achievements, leaderboards
- Playwright MCP setup for E2E testing

### ory-hydra-verification

Minimal implementation of Hydra's Login/Consent Provider pattern:
- Context pattern for passing user data between providers
- Skip handling for returning sessions
- ID token claim injection

## What's Here

- Code snippets that answer "what if..."
- Library experiments before committing to them
- Minimal reproductions of bugs (for science)
- Things I'll probably forget I wrote

## Rules

1. No rules. This is the sandbox.
2. Okay, one rule: if it works, consider moving it to `tools/`
3. If it doesn't work, that's also fine. Learning happened.

## Lifecycle

```
Idea → Sample → Works? → tools/
                  ↓
               Doesn't work? → Delete or keep for laughs
```

## Note

Code quality here ranges from "surprisingly clean" to "what was I thinking". Both are acceptable.
