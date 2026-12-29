# エージェント監督とレビューの改善 Implementation Plan

> **For agentic workers:** Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox syntax for tracking.

**Goal**　大きな変更でも指示、結果、レビューと検証を取り違えず、利用者が再開と次の操作を判断できるようにする。

**Architecture**　daemon は Git の照合・送信キュー・検証証跡を所有する。CLI と TUI は同じ要対応情報を用い、MCP は既存の子孫限定の読み取りを使う。新しい権限の委譲は行わない。

**Tech Stack**　Rust 1.99.0、Tokio、serde、clap、ratatui、Git。既存依存のみ。

**Spec**　[設計 §2、§5](../specs/2026-11-25-orchestrator-design.md) と [決定事項](../../orchestrator/PROGRESS.md#決定事項)。依頼は調査回答の末尾の5件を順番に計画・実装すること。以下のコマンド名、既定値、上限は実装判断。

## Global Constraints

- Linux / macOS、MSRV 1.94。socket のメッセージ上限 1 MiB は維持。変更後は protocol 11。旧 daemon への新操作を防ぐ。
- Git を含む子プロセスは既存の spawn_registry 経由。本文、パスを含む指示、スクリプト内容を tracing や通知に流さない。状態ファイルは 0600。端末の表示をエスケープする。
- 新規の管理 RPC は利用者限定。自動承認・自動再送・自動統合なし。既存の見届け、再接続、キー入力の制限は維持。
- 各段階で先に失敗を確認し、実装後に同じテストを再実行する。README と PROGRESS を同時に更新し、明示したパスだけをステージする。

## Review Focus

1. 2ページ目以後の変更でコメントの宛先が変わらないこと。スナップショットが変われば拒否。
2. 取り消しと送信の競合で別の指示を取り消さないこと。保存失敗は成功としない。
3. 通知や一覧移動が未読の要求に回答せず、再接続時に古い行を操作しないこと。
4. 中断後に過去の正常回答を今回の成功とみなさず、複数待機で子孫以外を読まないこと。
5. 検証中の変更、異常終了、レビュー後の差分変更で合格を引き継がないこと。

---

### Task 1: 大規模差分とページング

対象は dgc-protocol/src/review.rs、dgc-daemon/src/agent/review{.rs,/diff.rs}、dgc-cli/src/{commands,tui}/review.rs、output.rs。パスは crates/ 配下。
- [x] dgc-cli/tests/agent_cli.rs の run_review で24 KiB超の複数ページ、長い行、後半変更、範囲外を確認。現行では snapshot が null になる。
- [x] DiffQuery に1始まりの page と任意の snapshot を追加。Git の取得上限とページの上限を分け、完全な内容だけを照合する。上限超過、stat、未検証ファイルは引き続きプレビュー専用。
- [x] Diff にページ数と区分ごとの先頭行を付け、送信は全体の行番号で再照合。CLI の diff --page と TUI の [ / ] を同じ問い合わせにする。変更時は下書きを維持して再読込を要求。
- [x] bash scripts/verify.sh test run_review と20件のマージ再生で確認。小さい差分の表示と従来の証跡を維持。
- [x] feat(review) でコミット。

### Task 2: キューの確認と個別取り消し

対象は dgc-daemon/src/agent{.rs,/actor.rs,/runs.rs}、server{.rs,/authorization.rs,/auth_tests.rs}、dgc-protocol/src/{methods,ids}.rs、dgc-cli/src/commands/agent.rs。
- [x] dgc-cli/tests/agent_cli.rs の queue_control で稼働中・停止後、重複本文、古い ID、再開プレビュー、保存失敗を再現。
- [x] 各 QueueItem に永続 ID を付け、旧データは ID を確定してから返す。queue ls / show / cancel を利用者専用にする。稼働中は actor 内で直列化し、停止時は再開・削除と排他。表示件数と本文を制限。
- [x] resume ID --dry-run でキュー数、セッション、元の状態を確認。保留して再開する選択肢を提供。通常の resume と Run の空キュー制約は維持。
- [x] bash scripts/verify.sh test queue と test socket_auth で確認。取り消した指示を再起動後も送らない。
- [x] feat(queue) でコミット。

### Task 3: 要対応一覧と通知

対象は dgc-cli/src/commands/monitor.rs と tui/{backend,mod,state,update,render}.rs。CLI と TUI で要対応の判定処理を共有する。
- [x] monitor_ テストに結果不明・実行枠・スケジュール異常・重複通知の検査を追加。
- [x] 既存の attention の JSON を維持し、TUI の ! から同じ一覧を取得。対象への移動と承認操作を分離し、遅れた応答を捨てる。
- [x] 端末向けに明示起動の監視を追加。新規の入力待ち・失敗・完了・スキップを区別し、ID と状態だけを出力。再取得した同じ項目を繰り返し通知しない。
- [x] bash scripts/verify.sh test monitor_ と test permission_bell。偽プロバイダーによる TUI を記録。
- [x] feat(monitor) でコミット。

### Task 4: MCP のターン識別と複数待機

対象は dgc-daemon/src/answer.rs、dgc-cli/src/mcp/tools.rs と dgc-cli/tests/mcp.rs。
- [x] answer_outcome_mcp に中断前後のターン ID を追加。wait_agents で any/all、期限、重複、範囲外、承認待ちを検査。
- [x] get_agent / wait_agent に latest_turn_id、latest_outcome、last_answer_turn_id を追加。既存の4ページ、16 KiB、成功と連番の条件を共有し、欠損は不明にする。
- [x] wait_agents(agent_ids, mode, timeout_secs) を追加。全対象を先に認可。共通の期限と件数上限を設け、キャンセル時は待機を終了。権限待ちを親へ通知し、親に回答させない。
- [x] bash scripts/verify.sh test answer_outcome と cargo test --locked -p dgc-cli --test mcp。
- [x] feat(mcp) でコミット。

### Task 5: 独立レビューと複数検証

対象は dgc-daemon/src/{agent/review.rs,agent/runs.rs,script/mod.rs,store.rs}、dgc-protocol/src/{methods,review}.rs、dgc-cli/src/{commands/review.rs,output.rs} と認可表。
- [x] run_review で同一差分の2スクリプト、再実行、差分変更、古い証跡、独立レビューの起動と拒否条件を検査。
- [x] review checks AGENT にスクリプトごとの最新証跡と判定を表示。従来の最新1件も維持。開始・終了・現在が一致し、正常終了した検証だけ合格。本文は検証用非公開ファイルのみに保存。
- [x] review request AGENT --provider PROVIDER --snapshot HASH を利用者が明示実行。対象の最新完了、停止、作業場所、差分を照合し、元の会話を使わない独立したレビューを起動。対象とレビューの関連を保持し、元の差分との一致を確認できるようにする。モデルの回答をテスト結果に混ぜない。
- [x] bash scripts/verify.sh test run_review と test socket_auth。レビュー結果の自動返送やマージなし。
- [x] feat(review) でコミット。

## 実装後の確認基準と運用上の境界

| 順 | 主な確認手順 | 正常時の結果 | 操作を取りやめる条件 |
|---|---|---|---|
| 1 | `diff AGENT --files` → `--file PATH` → `--page N --snapshot HASH` | 24 KiBずつ、区分別の開始行は全体基準。2ファイル目が1ページだけでも開始行を表示 | スナップショット不一致で次ページ取得とコメント送信を拒否。各区分8 MiB超はプレビューに限定 |
| 2 | `resume ID --dry-run` → `queue ls ID` → `resume ID --hold-queue` → `queue cancel ID MESSAGE` または `queue release ID` | 旧記録の ID は初回管理時に固定。同文でも対象だけを取り消せる。保留は再起動後も継続 | 確定済み ID の再利用、保留中の追加指示、保存失敗を拒否。保留中は queue.json v2 で旧版での送信を防止 |
| 3 | `attention --watch --timeout 30m` と TUI の `!` を併用 | 初回に既存の要対応を表示。新しい成功はエージェントとターン単位で1回。TUI は移動のみ | 古い通信結果を破棄。切断で監視終了。5秒ごとの取得間に消える状態は保証外 |
| 4 | `wait_agents` に 1〜8 個の子孫 ID と `all` または `any` を渡す | 指定順に状態を返す。最新成功と回答の ID が一致した場合だけ今回の回答として使用可能 | 重複・範囲外の ID で全件拒否。権限要求は待機を解除し利用者に委ねる |
| 5 | `review request` → `review show`、信頼したスクリプトごとに `review verify` → `review checks` | 同一作業場所で新規会話を作り、元の試行と独立レビューのターンを識別。検証結果は直近32種類を保持 | 起動中の差分変更、レビュー中の追加入力を拒否。終了未確認、差分不一致は合格にしない |

### 導入と切り戻し

1. 先に旧版で作業を終えるか、`dgc daemon stop --drain 10m` で終了を待つ。処理中の承認は利用者が判断する。
2. daemon と CLI/TUI のバイナリをプロトコル11にそろえる。既存の通常キューと最新1件の検証記録は読み込める。確認用の実データ変換は不要。
3. 旧版へ戻す場合、先に保留中の入力を確認する。送る意思のない指示は個別に取り消す。旧版は保留を含むキューを再開できず、過去の検証を1件しか扱えない。

## 最終検証

実 CLI のない PATH と一時 DGC_STATE_ROOT を使用。cargo fmt --all の後 bash scripts/verify.sh rust、guidance、tui-deps を実行。実サービスと macOS は実行環境を区別して報告する。ブランチ全体の差分と作業ツリーを確認する。
