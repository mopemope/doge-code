# WP5: タイトル長の上限、記録の削除、一覧のページング 実装計画

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking. Codex など superpowers が無い環境では、各タスクを上から順に実行し、完了ごとに `docs/orchestrator/PROGRESS.md` を更新してコミットする。

**Goal:** エージェントの記録が増えても `dgc ls`・TUI・MCP が動き続けるようにし、ユーザーが明示したときだけアーカイブ済みの記録を削除できるようにする。

**Architecture:**
- デーモンはタイトルを 256 B に制限する。
- `agent.list` は応答をサイズ予算内で打ち切り、続きを `next` で返す。クライアント（CLI、TUI、MCP）は `next` を辿る。
- 削除はユーザー接続専用の新 RPC `agent.purge` で行う。対象はアーカイブ済みだけ。状態ディレクトリはシンボリックリンクを辿らずに消す。
- 自動削除（保持期間）は既定で無効とし、`config.toml` で明示した場合だけ行う。

**Tech Stack:** 既存 crate のみ（新しい依存なし）。

**Spec:** [不足機能の実装計画](2026-12-12-orchestrator-gap-roadmap.md) の WP5、[improvements.md](../../orchestrator/improvements.md) の高 1。

## 計測と根拠（2026-12-12、develop `d9ba23e`）
- `agent.list` の 1 件は 442〜525 B。2,012 件で応答が 1,056,220 B になり、`ls` が「daemon sent a line longer than 1048576 bytes」で失敗した。
- スケジュールのタイトルは切り詰めていない（`schedule/manager.rs:581-585`）。プロンプトの上限 64 KiB に対し、16 回の実行で `ls` が壊れる。
- `Store::remove_agent`（`store.rs:201`）は本番で未使用。エージェントのファイル:
  - 記録: `<state>/agents/<id>.json`
  - 状態ディレクトリ: `<state>/agents/<id>/`。中身は `events.jsonl`、`events.jsonl.1`、`queue.json`。
- 一覧を呼ぶ箇所:
  - CLI `ls`: `commands/agent.rs:166-182`
  - TUI のスナップショット: `tui/backend.rs:558`
  - MCP `list_agents`: `mcp/tools.rs:357-396`。全件（アーカイブ済みを含む）を取り、親を辿って子孫に絞っている。

## Global Constraints
- `PROTOCOL_VERSION` を 5 から 6 に上げる（`Agent` と `AgentListParams` に項目を足し、RPC を 1 つ追加するため）。
- 新しい定数は `dgc-protocol` に置く。
  - `MAX_TITLE_BYTES: usize = 256`
  - `AGENT_LIST_PAGE_BYTES: usize = 786_432`（768 KiB。履歴の tail ページと同じ予算）
- `agent.purge` はユーザー接続専用。`server/authorization.rs` の表に User-only で登録し、MCP には出さない。
- tracing には ID、件数、状態、エラー種別だけを出す。タイトルや本文は出さない（`check-sensitive-logging.py`）。
- 削除はシンボリックリンクを辿らない。`std::fs::remove_dir_all` は Rust 1.58 以降、リンクを辿らずリンク自体を消す。ただしそれに頼る前に、`symlink_metadata` で種別を確かめる。
- 自動削除は既定で無効。

## 決めたこと（実装者が変えない）
- **タイトル:**
  - 256 B を超えるタイトルは、文字境界で 256 B 以内に切る（エラーにしない）。
  - 対象は `agent.create`（CLI、MCP、プロファイル経由を含む）、スケジュール由来、引き継ぎ（`handoff:` 前置）。
  - 既存の記録は書き換えず、`Agent` を返す RPC 応答で切る。
- **ラベル:** `agent.create` の `labels` は 32 組まで、キー 64 B・値 256 B まで。超えたら `INVALID_PARAMS`。スケジュールの `schedule` ラベルはこの範囲に収まる。
- **`AgentListParams` に加える項目（すべて `#[serde(default)]`）:**
  - `workspace_id: Option<WorkspaceId>`
  - `descendants_of: Option<AgentId>`: その ID の厳密な子孫だけを返す。アーカイブ済みの中間を経由する子孫も含む。
  - `after: Option<AgentId>`: カーソル。この ID より後（ID 順）から返す。
  - `limit: Option<u32>`: 既定 500、上限 1000。0 は `INVALID_PARAMS`。
- **応答:** `{"agents": [...], "next": <AgentId|null>}`。並びは ID 順（作成順）。
  - 件数が `limit` に達するか、次の 1 件を足すと JSON が `AGENT_LIST_PAGE_BYTES` を超える時点で打ち切る。続きがあれば、最後に入れた ID を `next` に入れる。ファイル名でカーソル以前を飛ばし、ページに必要な記録だけを読む。
  - 1 件だけで予算を超える場合も、その 1 件は返す。タイトルとラベルの上限があるので、実際には起きない。
- **`Agent.archived_at: Option<String>`**（`#[serde(default)]`、RFC 3339）:
  - アーカイブ時に設定する。
  - デーモンはリスナーの起動後、`archived_at` がないアーカイブ済みの記録に時刻を補完してから初回の保持期間処理を行う。時計が最新の作成時刻より遅れている場合は両方を見送り、次の実行で再試行する。
- **`agent.purge` のパラメータ:**
  - `ids: Vec<AgentId>` と `archived_before: Option<String>`（RFC 3339）は、どちらか一方だけを指定する。両方または両方なしは `INVALID_PARAMS`。
  - `dry_run: bool`（既定 false）。
- **`agent.purge` の結果:** `purged` と `skipped` は `AGENT_LIST_PAGE_BYTES` の範囲で返す。全件数は `purged_total` と `skipped_total`、省略の有無は `truncated`。`reason` は次のいずれか。
  - `not_found`
  - `not_archived`
  - `has_live_descendant`: アーカイブされていない子孫が残っている。消すと MCP の子孫判定とツリーが切れるため。
  - `error`: 対象の退避や記録ファイルの削除に失敗した。残りの処理は続ける。
- **削除の順序:** 排他中に状態ディレクトリを `.purging-<ID>-<UUID>` に退避し、記録ファイルを消す。シンボリックリンクはその場で unlink する。再帰削除は排他の外で行う。起動時、退避済みで記録が残る操作はアーカイブ・子孫条件を再確認し、退避先を片付ける。
- **排他:**
  - 候補と子孫をロック外で読み、`Shared::live` 内で作成世代が一致することを確認する。3 回まで取り直し、それでも一致しない場合だけ排他内で読み直す。退避と記録の削除には対象ごとに `Shared::live` とログスロットを取る。
  - 取ったあとに state が archived であることを確かめ直す。
  - 削除中・削除後のエージェントへの resume・send・subscribe は `NOT_FOUND` になり、記録を作り直さない。
  - そのエージェントを購読中のクライアントは、購読が終わる（エラーで構わない）。
- **CLI:**
  - `dgc purge ID...`
  - `dgc purge --archived-before DURATION`。DURATION は `30m`、`12h`、`7d` の形式で、現在時刻から引く。
  - `--dry-run` で対象だけを表示する。
  - 人間向けの出力は `purged ID`、`skipped ID (REASON)`、省略件数、最後に全件数を表示する。`--dry-run` では `would purge ID` と `N would be purged, M skipped (dry run)` にして、削除したと読めないようにする（2026-12-13 に変更）。
- **保持期間:**
  - `config.toml` のトップレベルに `archived_retention_days = N`（1〜3650）。未設定なら無効。
  - 設定されていれば、デーモンの起動時と 1 時間ごとに `archived_before = now - N 日` で purge する。
  - 実行結果は、件数だけを info で出す。
- **クライアントのページ追従:**
  - `dgc-client` に `list_agents(client, params) -> Vec<Agent>` を置く。`next` が null になるまで呼ぶ。
  - 全体の件数上限は設けない。ただし、`next` が `after` 以下の場合はエラーで止める。
  - CLI `ls`、TUI、MCP はこれを使う。
- **MCP `list_agents`:** `descendants_of: caller`、`include_archived: true` で取得する。出力の形とアーカイブ済みを含む意味は変えない。

## Review Focus
- purge と同時に走る resume、send、schedule の tick、heartbeat が、消した記録を作り直したり、panic したりしないこと。
- 状態ディレクトリやその中身がシンボリックリンクに差し替えられていても、リンク先を消さないこと。
- `next` の境界: ちょうど予算の位置、`limit` と同数、`after` が存在しない ID（削除済み）の場合でも、取りこぼしや重複が出ないこと。
- 監督下の接続からの `agent.purge` が `FORBIDDEN` になること（MCP・スクリプトからは消せない）。
- 保持期間の実行が、`archived_at` のない古い記録をアップグレード直後に消さないこと。

---

### Task 1: タイトルとラベルの上限

**Files:**
- Modify: `crates/dgc-protocol/src/lib.rs`（`MAX_TITLE_BYTES`）、`crates/dgc-daemon/src/agent.rs`（create と、get・list の応答）、`crates/dgc-daemon/src/schedule/manager.rs`、`crates/dgc-daemon/src/handoff.rs` または `agent.rs` の handoff
- Test: `crates/dgc-daemon/tests/agent_manager.rs`（既存の名前を確認）、スケジュールのテスト

**Interfaces:**
- Produces: `dgc_protocol::truncate_title(&str) -> String`（文字境界で `MAX_TITLE_BYTES` 以内）、`MAX_TITLE_BYTES`

- [x] Step 1: 失敗するテストを書く。
  - `long_titles_are_cut_at_a_char_boundary`: 1,000 B のマルチバイトのタイトルで create すると、記録のタイトルが 256 B 以内で有効な UTF-8 になり、元の文字列の前方一致になる。
  - `schedule_titles_are_bounded`: 6,000 文字の 1 行プロンプトを持つスケジュールの実行で作られたエージェントのタイトルが 256 B 以内になる。
  - `oversized_labels_are_rejected`: 33 組、または値が 257 B のラベルは `INVALID_PARAMS`。
- [x] Step 2: `bash scripts/verify.sh test long_titles_are_cut_at_a_char_boundary` などで FAIL を確認する。
- [x] Step 3: 実装する。既存の長いタイトルは、`agent.get` と `agent.list` の応答でだけ切る。
- [x] Step 4: テストが通ることを確かめ、コミットする。`fix(daemon): bound agent titles and labels`

### Task 2: `agent.list` のページングとフィルタ

**Files:**
- Modify: `crates/dgc-protocol/src/methods.rs`（`AgentListParams`、応答型 `AgentListResult { agents, next }`）、`crates/dgc-protocol/src/lib.rs`（`AGENT_LIST_PAGE_BYTES`、`PROTOCOL_VERSION` = 6）、`crates/dgc-daemon/src/handlers.rs`（`agent_list`）、`crates/dgc-client/src/lib.rs`（`list_agents`）、`crates/dgc-cli/src/commands/agent.rs`、`crates/dgc-cli/src/tui/backend.rs`、`crates/dgc-cli/src/mcp/tools.rs`
- Test: `crates/dgc-daemon/src/handlers.rs` の tests、`crates/dgc-cli/tests/agent_cli.rs`、`crates/dgc-cli/tests/mcp.rs`

**Interfaces:**
- Consumes: Task 1 の `truncate_title`
- Produces: `AgentListResult`、`dgc_client::list_agents(&mut Client, AgentListParams) -> Result<Vec<Agent>, ClientError>`

- [x] Step 1: 失敗するテストを書く。
  - `agent_list_pages_stay_under_the_budget`: アーカイブ済みのエージェントを 3,000 件、`Store::put_agent` で直接作る。各ページの JSON が `AGENT_LIST_PAGE_BYTES` 以下になり、全ページの和が全件と一致し、ID 順で重複がない。
  - `agent_list_limit_and_after`: `limit` の境界、`after` が削除済みの ID でも続きから返る、`limit: 0` は `INVALID_PARAMS`。
  - `agent_list_filters_descendants_and_workspace`: `descendants_of` がアーカイブ済みの中間を経由する孫を含み、自分自身と無関係なエージェントを含まない。`workspace_id` で絞れる。
  - `ls_all_lists_thousands_of_agents`（CLI）: 3,000 件の記録で `dgc ls --all` と `--json` が成功する（修正前は 1 MiB 超過で失敗する）。
  - MCP の既存テストが通り、`list_agents` の出力形が変わらない。
- [x] Step 2: FAIL を確認する。
- [x] Step 3: 実装する。クライアントは `list_agents` で `next` を辿る。同じ `next` が 2 回続いたらエラーにする。
- [x] Step 4: テストが通ることを確かめ、コミットする。`feat(daemon): page agent.list and filter it on the server`

### Task 3: `archived_at` と `agent.purge`

**Files:**
- Modify: `crates/dgc-protocol/src/model.rs`（`Agent.archived_at`）、`methods.rs`（`AGENT_PURGE`、`AgentPurgeParams`、`AgentPurgeResult`、`PurgeSkipReason`）、`crates/dgc-protocol/src/rpc.rs` または `RpcMethod` の定義箇所、`crates/dgc-daemon/src/server/authorization.rs`（User-only）、`crates/dgc-daemon/src/server.rs`（ディスパッチ）、`crates/dgc-daemon/src/agent.rs`（archive で `archived_at`、起動時の補完、purge 本体）、`crates/dgc-daemon/src/store.rs`（状態ディレクトリを含む削除）、`crates/dgc-cli/src/main.rs`、`crates/dgc-cli/src/commands/agent.rs`（`purge` サブコマンド）
- Test: `crates/dgc-daemon/tests/agent_manager.rs`、`crates/dgc-daemon/src/server/auth_tests.rs`、`crates/dgc-cli/tests/agent_cli.rs`

**Interfaces:**
- Produces: `AgentManager::purge(params: AgentPurgeParams) -> Result<AgentPurgeResult, AgentError>`（Task 4 が使う）

- [x] Step 1: 失敗するテストを書く。
  - `purge_removes_only_archived_agents`: archived は記録・状態ディレクトリともに消える。idle と stopped は `not_archived` で残る。存在しない ID は `not_found`。
  - `purge_keeps_archived_parents_of_live_children`: 子が生きている archived の親は `has_live_descendant` で残る。
  - `purge_does_not_follow_symlinks`: 状態ディレクトリ自体、およびその中の `events.jsonl` をリンクにし、リンク先に一時ディレクトリのファイルを置く。purge 後もリンク先が残る。
  - `purge_dry_run_changes_nothing`。
  - `purge_archived_before_uses_archived_at`: 境界の前後で消える・残るが分かれる。`archived_at` のない記録は、起動時の補完で起動時刻が入る。
  - `purge_races_with_resume_and_send`: purge と resume・send を並行に繰り返しても panic せず、消えた記録が作り直されない。
  - auth のテスト: 監督下の接続からの `agent.purge` が `FORBIDDEN`。
  - CLI: `dgc purge ID`、`--archived-before 7d`、`--dry-run` の出力。引数なしはエラー。
- [x] Step 2: FAIL を確認する。
- [x] Step 3: 実装する（決めたことに従う）。
- [x] Step 4: テストが通ることを確かめ、コミットする。`feat: purge archived agents explicitly`

### Task 4: 保持期間による自動削除、文書、検証

**Files:**
- Modify: `crates/dgc-daemon/src/config.rs`（`archived_retention_days`）、`crates/dgc-daemon/src/server.rs` または `lib.rs`（起動時と 1 時間ごとの実行）、`README.md`、`docs/orchestrator/PROGRESS.md`、`docs/orchestrator/improvements.md`（高 1 を対応済みに）、`docs/superpowers/plans/2026-12-12-orchestrator-gap-roadmap.md`（WP5 の状態）、AGENTS.md（state ファイルの記述が変わる場合のみ）
- Test: config のテスト、`agent_manager.rs`

- [x] Step 1: 失敗するテストを書く。
  - `retention_days_is_validated`: 0 と 3651 は設定エラー。
  - `retention_purges_old_archived_agents_at_startup`: `archived_at` が保持期間より古い記録だけが、起動時の実行で消える。
- [x] Step 2: FAIL を確認する。
- [x] Step 3: 実装する。1 時間ごとの実行は既存のタイマー（schedule の tick など）に相乗りするか、専用タスクにする。正常停止で止まること。
- [x] Step 4: README を更新する。
  - `dgc purge`
  - `archived_retention_days`
  - 一覧のページングで、大量の記録でも `ls` が動くこと
  - タイトルとラベルの上限
  - プロトコル版 6
- [x] Step 5: `cargo fmt --all`、`bash scripts/verify.sh rust`、`bash scripts/verify.sh guidance`、`bash scripts/verify.sh tui-deps` を実行する。PROGRESS の「現在の作業」と「検証記録」を更新してコミットする。`feat(daemon): purge archived agents after an opt-in retention period`
