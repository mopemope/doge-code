# WP3: `AskUserQuestion` と `ExitPlanMode` の中継 実装計画

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Claude の質問（`AskUserQuestion`）にユーザーが CLI と TUI で回答でき、計画（`ExitPlanMode`）は全文を読んでから承認または理由付きで却下できるようにする。あわせて、WP1 から持ち越した既定の権限モードを `manual` にする。

**Architecture:**
- プロトコルに `PermissionKind::Question` と `PermissionKind::Plan` を加える。`PendingPermission` には構造化した質問と計画本文を持たせる。
- `permission.respond` は回答（`answers`）と却下の理由（`message`）を運ぶ。検証はデーモンが行う。
- Claude アダプタは、回答を `updatedInput.answers` に、理由を deny の `message` に変換する。
- CLI には `dgc permit answer` と `dgc permit show`、`deny --message` を加える。TUI の権限ダイアログには、ユーザーが選んだ「ダイアログで回答」の操作を加える。

**Tech Stack:** Rust 1.99.0（MSRV 1.94）、serde、ratatui。依存は追加しない。

**Spec:** [ロードマップ WP3](2026-12-12-orchestrator-gap-roadmap.md#wp3-askuserquestion-と-exitplanmode-を正しく中継するp1)、[設計](../specs/2026-11-25-orchestrator-design.md)、AGENTS.md「Security invariants」「TUI permission safety」、[Agent SDK: user input](https://code.claude.com/docs/en/agent-sdk/user-input)

## 決めたこと

### ユーザーの選択（2026-12-15）
- **TUI:** 「ダイアログで回答」。
  - 数字キーで選ぶ。複数選択の質問では、数字キーで選択肢にカーソルを移し、Space で切り替える。
  - `o` で「その他」の 1 行入力を開く。
  - Enter で送信する。送信できるのは、全問に回答済みで、arming が済み、質問を最後まで読んだ（`seen_end`）ときだけ。
  - 質問では `a` と `s` を使わない。`d` は拒否。
  - 入力欄を閉じると arming をやり直す。
- **WP1 の持ち越し:** 「manual を渡す」。`--mode` もプロファイルのモードもない Claude の起動と再開では、`--permission-mode manual` を渡す。リポジトリやユーザー設定の `defaultMode` は dgc 経由では効かない。allow ルールは従来どおり Claude が適用する。

### 公式ドキュメントで確認したこと（2026-12-15）
- **`AskUserQuestion` の input:** `{questions: [{question, header, options: [{label, description}], multiSelect}]}`。1〜4 問、各 2〜4 択、`header` は 12 文字まで。
- **許可の応答:** `{behavior: "allow", updatedInput: {questions: <元のまま>, answers: {<質問文>: <ラベル>}}}`。
  - 複数選択はラベルの配列か、`", "` で連結した文字列。
  - 「その他」は、入力した文字列をそのまま値にする。
- **`ExitPlanMode`:** Agent SDK の文書には input の記載がない。2.1.346 の記録では `{}` で、計画のファイルパスは許可の後の `tool_use_result.filePath` にしか現れなかった。何を本文として表示するかは Task 1 の記録で決める。
- **Codex:** app-server の `item/tool/requestUserInput` は対象外。現状どおり JSON-RPC のエラーを返す。ロードマップの保留に記録する。

### Task 1 の記録の結論（Claude Code 2.1.347、2026-12-15）
- **計画の本文:** 計画ファイルが書かれた後の `ExitPlanMode` の `can_use_tool` の input には、`plan`（その時点の全文）と `planFilePath` が入る。Edit で直した後の再提出でも、次の要求に修正後の全文が入る。
  - 表示する本文は、各要求の `input.plan` だけにする。直前の Write や会話文から推定はしない（古い本文で承認させないため）。
  - `planFilePath` は本文の前に 1 行で表示する（escape する。`tracing` には出さない）。
  - `plan` が文字列でない、または無い場合（2.1.346 の記録のように計画ファイルがない場合）は、`body: None` にする。summary とダイアログに `Claude sent no plan text` と表示する。承認と拒否はどちらもできる。
- **複数選択の回答:** ラベルの配列で返す。`other` があれば配列の末尾に加える。単一選択はラベルか `other` の文字列で返す。
- **拒否の理由:** deny の `message` は、エージェントに `tool_result`（`is_error:true`）の本文としてそのまま届く。理由がない拒否は、従来の固定文を使う。
- **manual モード:** `--permission-mode manual` で起動すると、`initialize` と `system/init` は `default` と報告する。既存の対応（`manual` を `default` として照合する）を保つ。

### プロトコル（版 7）
- **`PermissionKind`:** `Question` と `Plan` を加える。
- **`PendingPermission` に加える欄:**
  - `questions: Option<Vec<PermissionQuestion>>`
  - `body: Option<String>`（計画本文、64 KiB まで）

  どちらも `#[serde(default, skip_serializing_if = "Option::is_none")]` にする。
- **質問の型:**
  - `PermissionQuestion { question: String, header: String, options: Vec<QuestionOption>, multi_select: bool }`
  - `QuestionOption { label: String, description: String }`
- **`PermissionRespondParams` に加える欄:** `answers: Option<Vec<QuestionAnswer>>` と `message: Option<String>`。
  - `QuestionAnswer { labels: Vec<String>, other: Option<String> }`
  - `answers` は質問の順に 1 件ずつ並べる。
- **上限:**
  - `MAX_ANSWER_BYTES = 4096`（「その他」1 件）
  - `MAX_DENY_MESSAGE_BYTES = 16384`
  - `MAX_PLAN_BODY_BYTES = 65536`。超えた分は UTF-8 の境界で切り、`body_truncated: bool` を立てる。
- **`PROTOCOL_VERSION`:** 7。

### デーモンでの検証（`INVALID_PARAMS`、文言にユーザーの文字列を含めない）

| 要求 | `Allow` | `AllowForSession` | `Deny` |
|---|---|---|---|
| `Question` | `answers` が必須。件数は質問数と一致すること。各ラベルは選択肢に含まれ、重複しないこと。単一選択はラベル 1 個か `other` のどちらか一方。複数選択は 1 個以上。`other` は空白だけでなく、上限以内。 | 拒否 | `message` は任意 |
| `Plan` | `answers` を拒否 | 拒否 | `message` は任意 |
| その他 | `answers` を拒否。`message` も拒否 | 従来どおり | Claude の要求なら `message` は任意 |

- **Codex の要求:** `message` を付けると `INVALID_PARAMS` にする（Codex の拒否は理由を運べない）。
- **質問の形式が想定外の場合:** 質問が 0 個または 5 個以上、選択肢が 1 個以下または 10 個以上、ラベルが空、同じ質問文がある、のいずれか。`questions: None` で提示し、`Allow` は拒否して `Deny` だけを受け付ける。summary にその旨を書く。
- **`Allow` で Question に答えようとした場合:** 案内文は `this request is a question; answer it with dgc permit answer`。

### TUI
- **ダイアログの本文:** 質問は次の形で表示する。全行を `seen_end` の対象にし、`permission_layout` を共有する。
  - `Q1/2 [Color] Which color do you prefer?`
  - 番号付きの選択肢
  - 「その他」の行
  - 選択状態
- **キー（入力欄が閉じているとき）:**
  - `1`〜`9`: 選択（単一選択）、またはカーソル移動（複数選択）
  - Space: 切り替え（複数選択）
  - Tab / Shift-Tab: 質問の移動
  - `o`: 「その他」の入力欄を開く
  - Enter: 送信
  - `d`: 拒否
  - `m`: 理由付きの拒否の入力欄を開く（Claude の要求だけ）
  - Esc: 閉じる
  - ↑↓、PgUp/PgDn: スクロール
- **入力欄が開いているとき:** すべてのキーは文字として入る。bracketed paste は 1 行として入る。
  - 「その他」の入力欄: Enter で確定し、Esc で破棄する。閉じたら `PERMISSION_ARM_TICKS` をやり直す。
  - 理由の入力欄: Enter で理由付きの拒否を送る。
- **計画:** 本文の全行を `seen_end` の対象にする。`a` で承認、`d` で拒否、`m` で理由付きの拒否。`s` は表示しない。
- **切り詰め:** 本文が切り詰められている場合は、その旨を本文の末尾に表示する。

## Global Constraints
- AGENTS.md の Security invariants と TUI permission safety を弱めない。TUI の規則の変更は PROGRESS の決定事項に記録し、AGENTS.md の該当節も更新する。
- `tracing` には回答、理由、質問文、計画本文を出さない（ID、種別、件数だけ）。これらは 0600 の `events.jsonl` と状態ファイルにだけ保存する。`check-sensitive-logging.py` を通す。
- 人間向けの出力は `output::escape_text` / `escape_line` を通す。
- テストでは実際の `claude` や `codex` を使わない。`dgc-fake-provider` と、synthetic と明記した手書きシナリオを使う。例外は Task 1 の記録と Task 6 の実機確認。
- 実プロバイダを使う場合の規則:
  - Claude は `--model haiku` だけ。自動承認系のモードは使わない。
  - 使い捨てリポジトリはスクラッチ領域に作る。`CLAUDE*` / `CLAUDECODE` 変数は子の環境から除く。
  - `~/.claude` や資格情報のファイルは読まない。
  - 許可するのは、各シナリオに書いた `AskUserQuestion` の回答と `ExitPlanMode` だけ。それ以外の権限要求は拒否する。
- 依存は追加しない。固定ツールチェーン 1.99.0 を使い、MSRV 1.94 を守る。

## Review Focus
1. **回答欄の入力が承認に化けない:** 「その他」や理由の入力欄で打った `a`、`s`、`d`、Enter、数字が、承認・拒否・選択として扱われない。入力欄を閉じた直後のキーも、arming が済むまで無視される。
2. **想定外の質問形式:** 同じ質問文、11 個の選択肢、空のラベル、制御文字や bidi 文字を含む header。いずれも許可できず、拒否はでき、表示は escape される。
3. **長い計画:** 64 KiB を超える本文では、切り詰めたことを表示する。`seen_end` は表示する全行に対して判定する。
4. **送信と取り消しの競合:** 回答を送信中にプロバイダが要求を取り消す（中断など）。回答は届かず `NotFound` になり、TUI はダイアログを閉じる。
5. **Codex の要求への `message` と `answers`:** どちらも `INVALID_PARAMS` で、何も承認されない。

---

### Task 1: 現行の Claude で wire を記録する（実機）

**Files:**
- 新規 `crates/dgc-daemon/tests/fixtures/claude/*.jsonl`
- `crates/dgc-daemon/tests/fixtures/README.md`
- `claude.rs` の検証済みバージョンのコメント

- [x] Claude Code 2.1.347 で、fixtures README の手順と伏せ字の規則に従って記録する。記録器はコミットしない。
  - `plan_written_deny_message`: `--permission-mode plan --settings '{"useAutoModeDuringPlan":false}'`。依頼は「短い計画を計画ファイルに書いてから `ExitPlanMode` を呼ぶ」。記録で確かめること:
    - 計画ファイルへの Write/Edit が `can_use_tool` に来るか
    - `ExitPlanMode` の `can_use_tool` の input に計画本文（`plan` など）が入るか
    - deny の `message`（例: 「Add a test step」）がエージェントにどう届くか
    - 次のモデルの動作
  - `ask_user_question_multi`: 2 問（1 問は `multiSelect: true`）。複数選択の回答を配列で返す記録と、`", "` で連結した文字列で返す記録を 1 本ずつ取る。
  - `ask_user_question_other`: 単一選択の質問に、選択肢にない自由入力の文字列を返す。
  - `ask_user_question_deny_message`: 理由付きで deny する。
  - `manual_mode_init`: `--permission-mode manual` での `system/init` の `permissionMode`。
- [x] fixtures README に「Plan と質問（2.1.347）」の節を追加する。内容は観測した事実と、表示する計画本文の出どころの結論。
- [x] **ここで止めて報告する。** 計画本文の出どころが input にない場合は、Task 3 の計画本文の扱いを統括者が決める。
- [x] Commit: `test(provider): record Claude 2.1.347 question and plan wire`

### Task 2: 既定の権限モードを manual にする（WP1 の持ち越し）

**Files:** `crates/dgc-daemon/src/provider/claude.rs`（起動引数）、Claude アダプタのテスト、README（`--mode` の説明と Security の節）

- [x] **テストを書く:**
  - `claude_launch_without_mode_passes_manual`: `spec.mode: None` で起動と再開をすると、引数に `--permission-mode manual` が入る。
  - `claude_launch_keeps_explicit_mode`: 明示したモード（`acceptEdits`、`plan`）はそのまま渡す。
- [x] 失敗することを確かめ、実装し、成功させる。エージェントの記録の `mode` は `None` のまま変えない。
- [x] README を更新する。`--mode` を省略すると Claude は `manual` で起動し、リポジトリやユーザー設定の `defaultMode` は適用されないこと。
- [x] Commit: `fix(provider): start Claude in manual mode when no mode is given`

### Task 3: プロトコル、デーモンの検証、Claude アダプタ

**Files:**
- `dgc-protocol/src/{model.rs,methods.rs,lib.rs}`
- `dgc-daemon/src/{agent.rs,handlers.rs}`
- `provider/{mod.rs,claude.rs,codex.rs}`（応答の型の変更）
- テストとシナリオ

**Interfaces:**
- Produces（Task 4 と Task 5 が使う）:
  - 「決めたこと」のプロトコルの型
  - provider の `respond_permission(&mut self, provider_request_id: &str, response: PermissionResponse)`。`PermissionResponse { decision: Decision, answers: Option<Vec<QuestionAnswer>>, message: Option<String> }` は `dgc-daemon` 内部の型。

- [x] **テストを書く:**
  - プロトコルの単体テスト:
    - 版 7 の往復
    - 新しい欄がないときは省略される
    - 本文の切り詰めが UTF-8 の境界で行われる
  - Claude アダプタ（synthetic シナリオ）:
    - `ask_user_question_is_question_kind`: 構造化された質問になる。
    - `question_answers_reach_updated_input`: 単一選択、複数選択（Task 1 で決めた形）、「その他」。
    - `question_deny_carries_message`
    - `malformed_question_is_deny_only`
    - `exit_plan_mode_is_plan_kind_with_body`（本文は Task 1 の結論に従う）
    - `plan_deny_carries_message`
  - デーモン（`server.rs` か `agent` のテスト）:
    - `respond_validates_question_answers`: 表の各行を検証する。件数違い、未知のラベル、単一選択に 2 個、空の other、上限超過、`AllowForSession` がそれぞれ `INVALID_PARAMS` になる。要求は残る。
    - `respond_rejects_message_for_codex`
    - `respond_rejects_answers_for_non_question`
  - `tracing` に回答と理由が出ないことは `check-sensitive-logging.py` と既存のログテストで確かめる。
- [x] 失敗することを確かめ、実装し、成功させる。
- [x] Commit: `feat: relay Claude questions and plans with answers and reasons`

### Task 4: CLI

**Files:** `crates/dgc-cli/src/commands/permit.rs`、`crates/dgc-cli/src/output.rs`、`crates/dgc-cli/tests/`、README

- [x] **テストを書く:**
  - `permit_answer_sends_choices_and_other`: `dgc permit answer ID --choice 1=blue --choice 2=a --choice 2=b --other 3=TEXT`。番号は 1 始まりの質問番号。偽プロバイダに届いた `updatedInput.answers` を確かめる。
  - `permit_allow_on_question_points_to_answer`: 案内文で失敗し、要求は残る。
  - `permit_deny_with_message`
  - `permit_show_prints_questions_and_plan`: 質問、番号付きの選択肢、計画本文（escape 済み）を表示する。
  - `permit_ls_marks_questions_and_plans`: 1 行表示に種別が出る。
- [x] 失敗することを確かめ、実装し、成功させる。
- [x] README の `dgc permit` の節を更新する。
- [x] Commit: `feat(cli): answer questions and deny with a reason`

### Task 5: TUI の質問と計画のダイアログ

**Files:** `crates/dgc-cli/src/tui/{state.rs,update.rs,render.rs,layout.rs}`、`backend.rs`（応答の送信）、TUI のテスト、AGENTS.md「TUI permission safety」、README

- [x] **テストを書く**（`update.rs` と `render.rs` の既存のテストの書き方に従う）:
  - `question_enter_requires_all_answers_armed_and_seen_end`
  - `question_digits_select_and_space_toggles_multi`
  - `question_a_and_s_are_ignored`
  - `other_field_swallows_keys`: 入力欄では `a`、`d`、Enter、数字が文字として入るか確定になり、送信されない。
  - `closing_other_field_rearms`
  - `paste_goes_into_open_field_only`
  - `deny_message_field_sends_deny_with_message`
  - `plan_body_needs_seen_end_for_a`
  - `plan_hides_s`
  - `long_plan_shows_truncation_notice`
  - `question_render_escapes_header_and_labels`
  - `cancelled_question_closes_dialog`
- [x] 失敗することを確かめ、実装し、成功させる。
- [x] AGENTS.md の「TUI permission safety」に、回答欄と理由欄の規則を追記する。`check-agent-guidance.py` を通す。
- [x] README に TUI のキーを書く。
- [x] tmux の `capture-pane` で、質問と計画のダイアログの画面を取る。
- [x] Commit: `feat(tui): answer questions and review plans in the permission dialog`

### Task 6: 文書と実機確認

- [x] **実機確認**（統括者が実施、2026-12-15。Claude haiku、一時的な状態ルートと使い捨てリポジトリ。結果は PROGRESS の検証記録）:
  - CLI で `AskUserQuestion` に回答し、エージェントが回答を受け取る。
  - TUI でも同じことを確かめる。
  - plan モードの計画を理由付きで却下し、エージェントがその理由を受け取る。
  - `--mode` なしの起動で `--permission-mode manual` を渡し、`system/init` の `permissionMode` が `default` になる。
- [x] PROGRESS を更新する。
  - 現在の作業
  - 決定事項（2026-12-15 のユーザーの選択 2 件と、計画本文の出どころ）
  - 検証記録
- [x] `docs/ai/architecture.md` の権限中継の節を更新する。
- [x] ロードマップの WP3 の状態と保留（Codex の `requestUserInput`）を更新する。
- [x] Commit: `docs: document question and plan relay`
