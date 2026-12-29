# M16〜M18 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal**　1件の依頼から検証可能な変更、独立レビュー、修正までを安全に繰り返せるようにする。

**Architecture**　既存の Run 内の Task と Agent の履歴を正本にする。daemon で最新の証拠を照合し、CLI / TUI は入力と表示を担当する。プロバイダーの応答に操作権限を与えない。

**Tech Stack**　Rust 1.99.0、Tokio、serde、clap、ratatui、Git。依存追加なし。

**Spec**　[設計書](../specs/2026-11-25-orchestrator-design.md)、[引き継ぎ](../../orchestrator/PROGRESS.md)。依頼範囲は直前のロードマップ M16 → M17 → M18。以下のインターフェイスは実装判断。

## Global Constraints

- MSRV 1.94。Unix socket のみ。ユーザー専用の Run とレビュー RPC を維持。
- ブラケット貼り付け、質問全回答、全行閲覧、待機時間、Esc の確認を維持。外部投稿、代理承認、自動再送をしない。
- テストは一時 Git・DGC_STATE_ROOT・偽 CLI。実サービスと macOS の結果は別記。
- 変更単位で README と PROGRESS を更新。プロトコル変更時は両端を同時更新し daemon を再起動する。

## Review Focus

- 不完全な JSON や過去の成功が最新レビューとして通らない。
- 同じファイル内容のまま追加ターンが失敗した場合も検出する。
- 別の統合先の検証や別 SHA の PR を流用しない。
- 再実行で依頼を多重投入せず、元の未コミット変更を保持する。
- 入力先切替・遅延応答・端末サイズ変更で別の依頼に回答しない。

### M16 完了判定

- [x] `crates/dgc-cli/tests/agent_cli/{quality,milestones,delivery}.rs` に偽レビュー、後続失敗、必須チェック不足、PR 不一致の回帰テストを追加し旧版で失敗を確認。
- [x] `dgc-protocol/src/review.rs` と daemon の `agent/review{.rs,/quality.rs}` で最終 JSON を厳密に検証。approved は空の findings のみ許可。changes_requested の指摘は明示登録・解決し、再レビューを要求。未確定・失敗・古い対象を区別する。
- [x] `agent/workflow.rs` で最新ターンと停止を照合。require_integration に required_checks を追加し、同じ対象の最新統合を投入直前にも再確認。`agent/runs.rs` の依存実行も対象にする。
- [x] `agent/delivery.rs` で PR head を現在の単一タスクまたは統合の HEAD と照合。`commands/health.rs` の集計を turn に統一し、不明は不明のまま表示。
- [x] `bash scripts/verify.sh test m16_`、workflow、run_review、m15_、health_ を通し `feat(quality)` で記録。

### M17 開発の入口

- [x] `crates/dgc-cli/tests/agent_cli/dev.rs` でサブディレクトリからの開始、同一キー再取得、履歴、追加修正、再起動、元の checkout 保持をテスト。
- [x] `commands/dev.rs` と `main.rs` に dev と task を追加。カレント Git ルートを登録し、固定した base の専用 worktree で単独 Run を作成。既存 Agent からは元のコミットを明示的に引き継ぐ。
- [x] task status / history / wait / retry と追加指示を既存 Run・Turn・Review に接続。完了には現行のレビュー、必須検証、最新成功を要求。依頼の再送と照会を分離。
- [x] `dgc.json` と開発 workflow を用意し、実プロバイダーを PATH から除外。dry-run と `bash scripts/verify.sh test m17_` を確認し `feat(dev)` で記録。

### M18 対話画面

- [x] `dgc-daemon/tests/codex_adapter.rs` に合成通信の質問・計画・途中経過・推論強度のテスト。公式 [App Server](https://learn.chatgpt.com/docs/app-server) と既存記録を照合。
- [x] `provider/codex.rs` で質問を既存の承認経路に接続し、未対応と秘密入力は拒否。進捗と最終回答を分離。モデルと推論強度を明示選択可能にする。
- [x] `dgc-cli/src/tui/{state,update,render,input}.rs` に集中表示、複数行編集、ファイル補完、Markdown 表示を追加。既存の権限ダイアログを優先する。
- [x] `agent/review/diff.rs` で新規テキストを安全にプレビューし、変更後・シンボリックリンク・巨大入力をテスト。TUI から行コメント、検証、レビューを実行できるようにする。
- [x] `bash scripts/verify.sh test m18_`、tui::、codex_ を確認。端末記録を保存し `feat(tui)` で記録。

### 最終確認

- [x] 独立レビューの指摘5件をテストで再現。最新レビューの削除後に過去の承認が復活しないこと、未完了メッセージと配列形式の拒否、追加ターンの失敗の確定待ち、端末縮小時の入力欄の保護を確認。

- [x] cargo fmt --all、bash scripts/verify.sh rust / guidance / tui-deps、git diff --check を実行。実サービス認証、push、PR 作成は対象外。
