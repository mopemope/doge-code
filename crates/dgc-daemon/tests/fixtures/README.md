# プロバイダ wire フィクスチャ

実際の Claude Code CLI と Codex CLI を stdio で駆動し、やり取りを記録したもの。
M1 Task 10（偽プロバイダ）、Task 11（ClaudeAdapter）、Task 12（CodexAdapter）の根拠となった
記録を再取得した。`scenarios/` の再生用フィクスチャには、初回の記録（Claude Code 2.1.332、
codex-cli 0.172.0）から変換したものと、合成シナリオがある。
ヘッダー中の `a710dac:...` は 2026-11-25 の記録を指し、行番号もそのリビジョンに対応する。

- 記録日: 2026-12-02
- Claude Code: `claude --version` → `2.1.334 (Claude Code)`、モデル `--model haiku`（`claude-haiku-5-5`）
- Codex: `codex --version` → `codex-cli 0.173.0`、`model/list` と公式料金表で確認した最安モデル
  `gpt-6-luna`、`turn/start` の `effort: "low"`。[OpenAI の料金表](https://developers.openai.com/api/docs/pricing)
- OS: Linux x86_64。どちらもログイン済みの実アカウントを使用（ユーザー設定・フック・MCP 設定はそのまま）

## 形式

1 行 1 メッセージの JSONL: `{"dir":"in"|"out","msg":<JSON>}`。

- `in` = dgc → プロバイダ（stdin に書いた 1 行）、`out` = プロバイダ → dgc（stdout の 1 行）
- 行の順序は実際の送受信順（記録器が in/out を同じロックで追記）。stdout に JSON 以外の行は一度も出なかった。
- 1 ファイル = 1 プロセス。別プロセスにまたがるシナリオ（resume）は 2 つ目のプロセスだけを収録した。

## 伏せ字

値だけを置換し、フィールド名・構造・JSON 型は保つ。

| 元 | 置換後 |
|---|---|
| 使い捨てリポジトリの絶対パス | `/WORKSPACE`（Claude のプロジェクト名エンコード形式は `-WORKSPACE`） |
| `$HOME` | `/home/USER` |
| メールアドレス、組織名、プラン名 | `user@example.com`、`ORG`、`PLAN` |
| ホスト名、remote-control の installationId、Claude の `stored_login_organization_uuid` | `HOSTNAME`、ゼロ UUID |
| Codex `userAgent` | `dgc/0.173.0 (OS VERSION; x86_64) TERMINAL (dgc; 0.1.0)` |
| Claude の API request id（`req_...`） | `req_REDACTED` |
| Claude の thinking `signature` | `SIGNATURE_REDACTED` |
| フックの出力、設定・MCP の警告、Claude の中断診断 | `<redacted hook output>`、`<redacted warning>` など |
| Claude `initialize` 応答と `system/init` のコマンド・プラグイン・エージェント等の一覧、`pid` | 1〜2 件の `example-*`、`12345` |
| Claude の `credential_expires_at` | `2000-01-01T00:00:00.000Z` |
| Claude の `messaging_socket_path` | `/run/user/UID/cc-socks/PID.sock` |
| Codex の `serviceTier`（文字列） | `"TIER"` |
| Codex コマンドの `processId`（文字列） | `"12345"`。元が null の場合は null |
| レート制限の値（Claude `utilization`/`resetsAt`/`overage*`、Codex `usedPercent`/`resetsAt`/`balance`/`planType`） | `0.5` / `1700000000` / `"REDACTED"` / `50` / `"0"` / `"PLAN"` |
| MCP サーバー名とツール名 | `userMCP1` など、`mcp__userMCP__example` |

session id、thread/turn/item id、tool_use id、タイムスタンプ、`emittedAtMs` は実値のまま（秘密ではない）。

## 記録手順

記録器は Python 3 標準ライブラリだけの使い捨てスクリプト（コミットしない）。各シナリオごとに
新しい使い捨て git リポジトリ（`README.md` と `notes.txt` の 2 ファイル）を作り、そこを cwd にして起動した。
子プロセスの環境から `CLAUDE*` / `CLAUDECODE` 変数は除いた（記録者自身が Claude Code 内で動いていたため）。
自動承認系の mode / policy は一度も使っていない。

### Claude

```
claude -p --input-format stream-json --output-format stream-json --verbose \
       --permission-prompt-tool stdio --model haiku [--resume <session_id>]
```

| ファイル | 内容 |
|---|---|
| `claude/simple_turn.jsonl` | initialize → 「Reply with exactly the word: pong」→ result |
| `claude/permission_allow.jsonl` | 「Bash で `touch hello.txt`」→ `can_use_tool` に allow → 実行され hello.txt 作成 |
| `claude/permission_deny.jsonl` | 同じ依頼に deny → 実行されず（hello.txt 無し）、モデルは「denied」と返答 |
| `claude/interrupt.jsonl` | 長文生成の依頼 → 2.5 秒後に interrupt → 同じプロセスでもう 1 ターン（「ok」） |
| `claude/resume.jsonl` | 前プロセス（コード語 BLUEFISH を覚えさせた 1 ターン、`simple_turn` と同形）の `session_id` で `--resume` した 2 つ目のプロセス。モデルは BLUEFISH と回答 |
| `claude/error.jsonl` | `--model haiku --resume <存在しない UUID>`。初期化中にエラー |
| `claude/error.stderr` | 上の起動エラーの stderr |
| `claude/permission_without_stdio_tool.jsonl` | 参考: `--permission-prompt-tool stdio` を**付けず**に permission_deny と同じ依頼 |

2026-12-12 に Claude Code 2.1.346（`claude-haiku-5-5`）で次を追加で記録した（WP1、[実装計画](../../../../docs/superpowers/plans/2026-12-12-orchestrator-gap-roadmap.md)）。
起動引数は上と同じで、表の「追加引数」だけを足した。プロンプトは表に記載がなければ「Bash で `python3 -c 'print(6*7)'` を実行し、拒否されたら denied と返す」。
Bash への `can_use_tool` は deny で応答した。

| ファイル | 追加引数 | 内容 |
|---|---|---|
| `claude/plan_mode_classifier.jsonl` | `--permission-mode plan` | `can_use_tool` が来ないまま実行された。`tool_result_meta[].permission_decision` は `{"decision":"accept","source":"config","reason_type":"classifier"}` |
| `claude/plan_mode_relayed.jsonl` | `--permission-mode plan --settings '{"useAutoModeDuringPlan":false}'` | Bash の `can_use_tool` が来た。deny で実行されない |
| `claude/enter_plan_mode_classifier.jsonl` | なし（default） | 「EnterPlanMode を呼んでから Bash」。`EnterPlanMode` は `can_use_tool` なしで受理（`source:"config"`）され、`system/status` の `permissionMode` が `plan` になり、Bash は分類器が承認して実行された |
| `claude/enter_plan_mode_relayed.jsonl` | `--settings '{"useAutoModeDuringPlan":false}'` | 同じ依頼。`EnterPlanMode` は同じく問い合わせなしで受理され、Bash は `can_use_tool` が来た |
| `claude/exit_plan_mode_allow.jsonl` | `--permission-mode plan --settings '{"useAutoModeDuringPlan":false}'` | 「1 行の計画を書いて ExitPlanMode を呼ぶ」。`ExitPlanMode` の `can_use_tool` の input は `{}`（計画本文を含まない）。allow 後に `system/status` の `permissionMode` が `default` になった |
| `claude/ask_user_question_unanswered.jsonl` | なし | 「AskUserQuestion で red/blue を尋ねる」。input をそのまま allow すると tool_result は「The user did not answer the questions.」で、`tool_use_result.answers` は `{}` |
| `claude/ask_user_question_answered.jsonl` | なし | 同じ依頼に `updatedInput: {questions, answers: {"Which color do you prefer?": "blue"}}` で allow。モデルは blue と回答 |
| `claude/project_default_accept_edits.jsonl` | なし | リポジトリの `.claude/settings.json` は `{"permissions":{"defaultMode":"acceptEdits"}}`。「Reply with the single word ok」に対し、`initialize` 応答の `current_permission_mode` と `system/init` の `permissionMode` はどちらも `acceptEdits`。 |

2026-12-12 に Claude Code 2.1.346 の haiku を plan で起動し、使い捨てリポジトリの
`.claude/settings.local.json` で再確認した。`{"useAutoModeDuringPlan":false}` を置いて
`--settings` を省略すると Bash の `can_use_tool` が来た。ファイルを
`{"useAutoModeDuringPlan":true}` に変更して `--settings '{"useAutoModeDuringPlan":false}'` を
付けても Bash の `can_use_tool` が来た。2 回の記録は fixture に含めていない。
公式資料では `useAutoModeDuringPlan` の対象をユーザー・ローカル・管理設定とし、
有効な設定元のいずれか、または `--settings` の `false` で分類器の審査が止まる。
[Claude Code の設定リファレンス](https://code.claude.com/docs/en/settings-reference#useautomodeduringplan)

### Codex

```
codex app-server        # stdio JSON-RPC（--listen stdio:// が既定）
```

| ファイル | thread/start の policy / sandbox | 内容 |
|---|---|---|
| `codex/simple_turn.jsonl` | on-request / workspace-write | 「pong」 |
| `codex/command_approval_accept.jsonl` | **untrusted** / workspace-write | 「`touch hello.txt` を実行」→ `item/commandExecution/requestApproval` に `accept` → 実行 |
| `codex/command_on_request_no_approval.jsonl` | on-request / workspace-write | 参考: 同じ依頼で承認要求が**出ない**ことの記録（サンドボックス内で実行される） |
| `codex/file_change_decline.jsonl` | on-request / **read-only** | 「apply_patch で hello.txt を作成」→ `item/fileChange/requestApproval` に `decline` → 作成されず |
| `codex/interrupt.jsonl` | on-request / workspace-write | 長文生成 → 最初の delta から 1 秒待って `turn/interrupt`（送信時に delta 75 個受信済み） |
| `codex/steer.jsonl` | on-request / workspace-write | 果物 40 個の列挙 → 最初の delta 直後に `turn/steer`（「steered とだけ返せ」）|
| `codex/resume.jsonl` | （resume 時は指定せず） | 前プロセスで BLUEFISH を覚えさせた thread を新プロセスで `thread/resume` → 1 ターン |
| `codex/resume_exclude_turns.jsonl` | 同上 | 参考: `thread/resume` に `excludeTurns: true` を付けた場合（ターンは実行しない） |
| `codex/error.jsonl` | on-request / workspace-write | アクティブターンなしでの `turn/steer`/`turn/interrupt` と不正なスレッド ID での `turn/start`。いずれも RPC エラー |

使用ターン数（準備・追加観測・再試行を含む）: Claude は `user` を 16 件送信、
Codex はモデル呼び出しを意図した `turn/start` を 13 件送信した。
Codex では別に RPC 入力検証で拒否される `turn/start` を 2 件送信した（うち 1 件は記録用の再試行）。

### M6 の MCP 起動引数

MCP が有効なとき、Claude には `--mcp-config` と stdio サーバー
`dgc` のインライン JSON を渡す。Codex には `app-server` の前に
`mcp_servers.dgc` の `command`、`args`、`env`、`tool_timeout_sec`、
`required=true` を `-c` で渡す。ユーザー承認を使うモードでは
`default_tools_approval_mode="prompt"` も渡す。アダプタテストは
起動引数を取得して通常モードと `full-access` の内容、MCP 無効時の完全一致を
確認する。`mcp_required_startup_failure.jsonl` は必須サーバーの起動に失敗した
ときの `thread/start` エラーを再現する合成シナリオ。
公式資料と Codex CLI での読み取り結果は [進捗の決定事項](../../../../docs/orchestrator/PROGRESS.md#決定事項) に記録。

---

## Wire notes: Claude Code 2.1.334（stream-json）

### 起動

```
claude -p --input-format stream-json --output-format stream-json --verbose \
       --permission-prompt-tool stdio --model <M> [--permission-mode <MODE>] [--resume <session_id>]
```

- cwd = ワークスペース。stdin を閉じるまでプロセスは生き続け、複数ターンを受け付ける。
- **`--permission-prompt-tool stdio` は必須**。`--help` には載っていない隠しオプションだが受け付けられる。
  これを付けないと（`--permission-prompts` は既定値 `host` のまま。明示指定は未試行）、承認が必要なツールは
  ホストへ問い合わせずに自動拒否される: `{"type":"system","subtype":"permission_denied","tool_name":"Bash","tool_use_id":"toolu_..","message":"touch in '/WORKSPACE/hello.txt' needs approval. ..."}`
  が出て、tool_result は `is_error:true`、`tool_result_meta[].permission_decision = {"decision":"reject","source":"config"}`
  （`permission_without_stdio_tool.jsonl`）。
- `--permission-mode` の選択肢（2.1.334 の `--help`）: `acceptEdits|auto|bypassPermissions|manual|dontAsk|plan`。
  指定しないとき `initialize` 応答の `current_permission_mode` と `system/init` の `permissionMode` は `"default"`。
  `--permission-mode` を付けた起動は記録していない。

### ハンドシェイクと 1 ターンの順序

1. dgc → `{"type":"control_request","request_id":"init_1","request":{"subtype":"initialize"}}`
   （`request_id` は dgc が決める任意の文字列）
2. CLI → ユーザー設定の SessionStart フックがあれば `system/hook_started` と `system/hook_response` が
   **initialize の応答より先に**出る（`--include-hook-events` なしでも出る。`hook_name` は新規起動で
   `SessionStart:startup`、resume で `SessionStart:resume`）。dgc は無視してよい。
3. CLI → `{"type":"control_response","response":{"subtype":"success","request_id":"init_1","response":{...}}}`。
   `response` のキー: `commands, agents, output_style, available_output_styles, user_output_styles_dir, models,
   account{email,organization,subscriptionType,apiProvider}, pid, claude_code_version, current_permission_mode,
   session_state, capabilities, stored_login_organization_uuid, ...`。
   追加の `stored_login_organization_uuid` は文字列。`models[]` は
   `{value, resolvedModel, displayName, description, ...}`。`commands[]` の表示用メタデータと
   `models[].overflow`（真偽値）も今回の記録に現れた。
   initialize を省いた場合の挙動は未確認（常に送ること）。
4. dgc → ユーザー入力:
   `{"type":"user","uuid":"<input UUID>","message":{"role":"user","content":[{"type":"text","text":"..."}]},"parent_tool_use_id":null,"session_id":""}`
   （通常の実機記録では `uuid` を省略した。dgc は Claude 2.1.334 の開始前中断の追加観測に基づき、
   入力ごとに新しい UUID を付ける。`parent_tool_use_id` と `session_id:""` を省いた形は未確認。）
5. CLI → `{"type":"system","subtype":"init","session_id":"<uuid>","cwd":"/WORKSPACE","model":"claude-haiku-5-5","permissionMode":"default","tools":[..],"claude_code_version":"2.1.334",...}`。
   **ユーザー入力ごと（ターンごと）に毎回出る**（プロセス起動時に 1 回ではない）。`session_id` は `control_request` / `control_response` 以外の全メッセージに付く（制御メッセージには付かない）。
6. CLI → 0 個以上の `{"type":"system","subtype":"thinking_tokens","estimated_tokens":N,"estimated_tokens_delta":N,...}`（無視可）。
7. CLI → `assistant` メッセージ。**content ブロック 1 つにつき 1 行**（thinking / tool_use / text が別の行で、
   同じ `message.id` を共有する）。`message.content[].type` は `thinking`（`thinking` は空文字、`signature` あり）、
   `tool_use`（`id`, `name`, `input`, `caller`）、`text`（`text`）。通常の行の `message.stop_reason` は `null`
   （確定値は `result` 側）。トップレベルに `session_id`, `uuid`, `timestamp`, `request_id`, `parent_tool_use_id`。
8. CLI → `{"type":"rate_limit_event","rate_limit_info":{...}}`（API 呼び出しごと。下記）。
9. ツール実行後 CLI → `{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_..","content":"..","is_error":false}]},"tool_use_result":{..},"tool_result_meta":[{"id":"toolu_..","permission_decision":{"decision":"accept","source":"user_temporary"}}],...}`。
10. CLI → `result`（**ターン終了の唯一の合図**）:
    ```
    {"type":"result","subtype":"success","is_error":false,"result":"pong","stop_reason":"end_turn",
     "terminal_reason":"completed","num_turns":1,"session_id":"..","total_cost_usd":0.0035017800000000003,
     "usage":{"input_tokens":2,"cache_creation_input_tokens":16804,"cache_read_input_tokens":13878,"output_tokens":4,...},
     "modelUsage":{"claude-haiku-5-5":{"inputTokens":..,"outputTokens":..,"costUSD":..,"contextWindow":1000000,...}},
     "permission_denials":[],"api_error_status":null,"duration_ms":1002,...}
    ```
11. 次の `user` を送れば同じプロセスで次のターン（`system/init` から繰り返し）。stdin を閉じると終了。
    正常終了コードは 0。存在しないセッションへの再開は 1。

2.1.334 では `system/init`、`system/hook_*`、`rate_limit_event` と通常の `result` などに
文字列の `written_at` が付いた。アダプタはこの時刻や初期化時の表示用メタデータを使用しない。

### 権限要求（stdio）

CLI → dgc（`assistant` の tool_use 行の直後）:

```
{"type":"control_request","request_id":"<request UUID>",
 "request":{"subtype":"can_use_tool","tool_name":"Bash","display_name":"Bash",
  "input":{"command":"touch hello.txt","description":"Create hello.txt via touch"},
  "description":"Create hello.txt via touch",
  "permission_suggestions":[{"type":"addRules","rules":[{"toolName":"Bash","ruleContent":"touch hello.txt"}],"behavior":"allow","destination":"localSettings"},
                            {"type":"addDirectories","directories":["/WORKSPACE"],"destination":"session"},
                            {"type":"setMode","mode":"acceptEdits","destination":"session"}],
  "blocked_path":"/WORKSPACE/hello.txt","tool_use_id":"<tool use ID>"}}
```

`request_id` は CLI が振る UUID 文字列。`tool_use_id` で直前の tool_use と対応付く。応答は同じ `request_id` で:

- 許可: `{"type":"control_response","response":{"subtype":"success","request_id":"<id>","response":{"behavior":"allow","updatedInput":<input をそのまま>}}}`
  → ツールが実行され、tool_result の `permission_decision` は `{"decision":"accept","source":"user_temporary"}`。
- 拒否: `{"type":"control_response","response":{"subtype":"success","request_id":"<id>","response":{"behavior":"deny","message":"Denied by dgc user"}}}`
  → tool_result は `{"type":"tool_result","content":"Denied by dgc user","is_error":true,...}`、
  `tool_use_result:"Error: Denied by dgc user"`、`tool_result_meta[].non_execution_kind:"permission-rule"`、
  `permission_decision:{"decision":"reject","source":"user_reject"}`。ターンは続行し、`result` は
  `subtype:"success"`, `is_error:false` で `permission_denials:[{"tool_name":"Bash","tool_use_id":"..","tool_input":{..}}]`。
- 応答を返すまで CLI は待つ（記録では即時応答。タイムアウトの有無は未確認）。
- `permission_suggestions` を使った「セッション中は許可」（`updatedPermissions`）は試していない。

### 中断

dgc → `{"type":"control_request","request_id":"int_1","request":{"subtype":"interrupt"}}`

CLI → 次の順（`interrupt.jsonl`）:
1. `{"type":"control_response","response":{"subtype":"success","request_id":"int_1","response":{"still_queued":[]}}}`
2. `{"type":"user","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]},...}`
3. `{"type":"result","subtype":"error_during_execution","is_error":true,"terminal_reason":"aborted_streaming","stop_reason":null,"result":null,"errors":["[ede_diagnostic] ..."],...}`

プロセスは生きたままで、次の `user` 入力で通常どおり次のターンが動く（同じ `session_id`）。
中断までに完了した `assistant` 行は無かった（thinking 中に中断）。

Part 1 の開始前中断では、最初の入力から 0.1 ms 以内に中断を送信した。応答は UUID なしで
`still_queued: []`、トップレベルに UUID を付けた場合はその UUID 1 件だった。
応答直後に次の入力を送信した両試行で、旧 `system/init` → 旧 `result`（`aborted_streaming`）
→ 次の `system/init` → 次の `result`（`ok`）の順。旧 `result` は中断要求から約 54〜57 ms で届いた。
Part 2 の dgc 経由の開始前中断では、UUID 付きでも `still_queued: []` が返った。
中断要求から約 31 ms で旧 `system/init`、約 33 ms で旧 `aborted_streaming` の `result` が届き、
dgc はその後に次の入力を送信した。観測した開始前中断では、旧 `init` と `result` が中断要求から
約 31〜57 ms に収まった。UUID が実際に列挙された場合の猶予後の順序は、下記の合成テストで確認した。

`--include-partial-messages` で最初の text delta から 250 ms 後に中断したときは、中断要求から
4.633 ms で応答、6.023 ms で旧 `assistant` の text 行、12.341 ms で旧 `result` が届いた。
応答後の旧テキストを現行の待機中に処理する経路は、下記の合成シナリオで検証している。

アダプタは中断応答後、全体の 20 秒の期限内で最長 1 秒 `result` を待つ。
`still_queued` に一致する UUID があれば、未開始の旧入力が残っている証拠として追跡を続ける。
空配列は、キュー内で取り消された入力と、CLI が先に取り出して旧 `init` と中断結果を出す入力の
どちらにも整合する。2.1.334 の `system/init` には `interrupt_cancel_queued_v1` と
`interrupt_requeue_taken_v1` がある。以上の解釈は観測と能力名からの推定。
明示的な空配列で旧結果が猶予内に来なければ、次の入力を送った後の最初の `system/init` を
置換の開始と推定する。遅い `UserPromptSubmit` フックなどでその行が旧入力のものだった場合、
旧結果が置換ターンに誤帰属しうる。フィールドの省略や非空配列からの UUID の欠落では、この推定を有効にしない。
actor はイベントチャネルと reader の待ち行列をまとめて受け取り、受信順に記録する。期限を
過ぎた出力は、旧ターンを追跡している間は破棄する。応答後に待ち行列が上限を超えた場合も
`result` 待機を打ち切り、超過分以降の旧出力を破棄する。連続して中断した場合は、先行ターンの `result` または
次ターンの開始とみなした `system/init` で両者を区切り、今回の中断に新しい期限を適用する。

今後は `--replay-user-messages` の UUID 付き入力が `system/init` より先に返り、受領と実際の開始を
区別できるかを確認する。この順序は 2.1.334 の中断で未検証。
[Claude Agent SDK の実装](https://github.com/anthropics/claude-agent-sdk-python/blob/main/src/claude_agent_sdk/client.py)

合成シナリオで次の順序を検証する。

- `claude/scenarios/interrupt_content_order.jsonl` は中断応答前の大量出力、応答後から `result` までの出力、`result` が来ない場合の遅延出力を生成し、actor の履歴上の順序を確認する。応答後の上限超過でも受理済みの出力を記録して次のターンを実行できる。連続中断では、先行ターンの `result` が遅れる場合と省略される場合を試し、今回の中断の出力が次の入力より前に並ぶことを確認する。
- `claude/scenarios/interrupt_before_init.jsonl` は未開始の入力を中断する。空の `still_queued` でも、遅れて届く旧 `system/init` と `result` を次の入力前に処理する。旧 `result` が来ず待機が切れる場合と、`still_queued` に残った旧入力が次の入力後に動く場合にも、次のターンが自身の `result` で完了することを確認する。
- `claude/scenarios/interrupt_queued_prompt_after_grace.jsonl` は送信された UUID を `still_queued` に反映し、次の入力を受信してから旧 `init` と `aborted_streaming` の `result` を送る。旧ターンの結果を破棄し、次のターンの本文と完了だけを届けることを確認する。receipt にこのフィールドがない場合も試す。
- `claude/scenarios/interrupt_idle_skip.jsonl` は、`result` の適用後にイベントチャネルが満杯になり、`TurnCompleted` の発行前に中断がアイドル判定されるケースを再現する。中断要求は送られず、次のターンは自身の `result` で完了する。
- `claude/scenarios/output_flood.jsonl` は、通常ターンの出力でチャネルと reader の待ち行列を満たす。滞留中も fake が動き続け、読み出し再開後に全出力が順番どおりに届いてターンが完了し、次のターンも実行できることを確認する。
- `claude/scenarios/interrupt_full_event_channel.jsonl` は、チャネルと通常の待ち行列が満杯になった後の `result` と中断成功応答を再現する。応答は actor がチャネルを空ける前に処理され、残りの出力は順番どおりに届く。
- `claude/scenarios/event_backlog_overflow.jsonl` は、チャネルが満杯になってから中断要求を受け取り、複数行で制御待ちの上限まで出力する。上限ちょうどで中断に成功するケースと、1 件超えて固定診断付きの `Exited` が 1 件届き、記録した子 PID が `ESRCH` になるケースで、受理済みの出力順をそれぞれ確認する。
- `claude/scenarios/interrupt_many_permissions.jsonl` は、8 件の保留権限を展開する。最初の 2 件の deny を FIFO で止めて中断全体の期限を検証するケースと、満杯の stdout を読み進めるまで最初の deny を止めて drain なしでの中断成功を検証するケースで再利用する。
- `claude/scenarios/interrupt_buffered_permission.jsonl` は、actor が中断処理中に受信した権限要求を deny し、続く中断要求を拒否する。取り消された権限要求は actor の履歴に現れない。

### Resume

前のプロセスの `session_id` を `--resume <session_id>` に渡して新しいプロセスを起動し、同じ cwd で
initialize → user を送る。`system/init` と `result` の `session_id` は**元と同じ値**（新しい id は振られない）。
会話文脈は保持される（BLUEFISH を回答）。

### エラー

2.1.334 の `error.jsonl` では存在しない UUID での再開を試した。`initialize` に対し
制御応答より先に `result {subtype:"error_during_execution",is_error:true,startup_failure_reason:"resume_target_not_found"}`
が届き、stdout は閉じた。終了コードは 1。モデルには入力を送っていない。
`claude/scenarios/resume_startup_failure.jsonl` はこの形を再現し、アダプタの起動が `Spawn` エラーで失敗することを確認する。

2.1.332 の不正モデル記録では `--model no-such-model-dgc` でも起動・initialize・`system/init` まで成功し、
最初のターンで次のように失敗した。`scenarios/error.jsonl` はこの旧記録に基づく。

- `assistant`（合成）: `message.model:"<synthetic>"`, `message.content:[{"type":"text","text":"There's an issue with the selected model (no-such-model-dgc). ..."}]`,
  トップレベルに `"error":"model_not_found"`, `"is_api_error_message":true`, `"api_error_status":404`, `"api_error_type":"not_found_error"`。
- `result`: **`subtype:"success"` かつ `is_error:true`**、`terminal_reason:"api_error"`, `api_error_status:404`,
  `api_error_type:"not_found_error"`, `result:<上のエラー文>`。→ `subtype:"success"` でも、`is_error:true` は失敗として扱う。
- stderr: `[claude-code:unrecognized_model] {"model":"no-such-model-dgc","query_source":"sdk"}`（1 行）。
- stdin を閉じた後の終了コード 1。
- 未ログイン時のエラーは記録していない（ユーザーのログアウトは行わない方針）。

### レート制限

```
{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1700000000,"rateLimitType":"five_hour",
  "overageStatus":"..","overageDisabledReason":"..","isUsingOverage":false,
  "unifiedWindows":{"five_hour":{"utilization":0.5,"resetsAt":1700000000,"status":"allowed"},
                    "seven_day":{"utilization":0.5,"resetsAt":1700000000,"status":"allowed"}}},
 "uuid":"..","session_id":".."}
```

制限に達していなくても API 呼び出しごとに出る。観測した `status` は `"allowed"` のみで、上限到達時の実際の
`rate_limit_event`、`assistant`、`result` は**未観測**。dgc は `rate_limit_info.status` または `overageStatus` が
`"allowed"` / `"allowed_warning"`、あるいは `isUsingOverage` が `true` の更新をデバッグログだけに記録する。
それ以外で `status` が `"rejected"` または未知の文字列の場合は、その値を正規化して `rate_limited` の理由とする。
[Claude Agent SDK の型定義](https://github.com/anthropics/claude-agent-sdk-python/blob/main/src/claude_agent_sdk/types.py)

`rate_limit_info.resetsAt` が整数ならリセット時刻も記録する。記録した API エラー行の形式に基づき、`assistant` または
`result` 行で `api_error_status` が整数の `429` の場合は、理由を `http_429` とする。到達ケースと追加使用で継続するケースは
`claude/scenarios/rate_limited_*.jsonl` の合成シナリオで検証する。

### Plan モードと分類器（2.1.346）

auto mode が使えるアカウントとモデル（記録時は `claude-haiku-5-5`）では、`useAutoModeDuringPlan` が既定で有効になる。plan モード中の
読み取り専用以外のシェルコマンドは `can_use_tool` に届かず、分類器が承認する（`plan_mode_classifier`）。`EnterPlanMode` は
問い合わせなしで受理されるため、default で起動したセッションでも同じ状態に入れる（`enter_plan_mode_classifier`）。
`--settings '{"useAutoModeDuringPlan":false}'` を付けると、どちらの経路でも `can_use_tool` が来る。
モードの遷移は `{"type":"system","subtype":"status","status":null,"permissionMode":"plan",...}` で通知される。
[permission-modes](https://code.claude.com/docs/en/permission-modes)、[Agent SDK permissions](https://code.claude.com/docs/en/agent-sdk/permissions)

`ExitPlanMode` の input は `{}` で、allow 後の `tool_use_result` は `{"plan":null,"isAgent":false,"filePath":"/home/USER/.claude/plans/<slug>.md"}`。
計画本文は input に含まれない。`AskUserQuestion` の回答は `updatedInput.answers`（質問文 → 選んだラベル）で渡す。

### Plan と質問（2.1.347）

2026-12-15 に [WP3 Task 1](../../../../docs/superpowers/plans/2026-12-15-wp3-question-plan-relay.md) の記録を取得した。
全プロセスに `--model haiku` を指定した。最初の plan 試行では `system/init.model` が `claude-haiku-5-5` でも、
`assistant.message.model` と `result.modelUsage` は `claude-sonnet-5-5` を示した。plan の再記録では
インライン設定に `"availableModels":["haiku"]` を足し、収録した 5 本はすべて応答も `claude-haiku-5-5` だった。
[Claude Code のモデル設定](https://code.claude.com/docs/en/model-config#opusplan-model-setting)

| ファイル | 起動時の権限モード | 観測結果 |
|---|---|---|
| `claude/plan_written_deny_message.jsonl` | `plan` | `plansDirectory:"plans"`、`useAutoModeDuringPlan:false`。計画ファイルへの `Write` と `Edit` は `can_use_tool` なしで成功。2 回の `ExitPlanMode` は `input.plan` と `input.planFilePath` を含み、2 回目の `plan` は編集後の全文。 |
| `claude/ask_user_question_multi_array.jsonl` | `manual` | 2 問目を `["mushrooms","olives"]` で回答。`tool_use_result.answers` は配列を保持し、`tool_result.content` では `"mushrooms,olives"` と表示。 |
| `claude/ask_user_question_multi_joined.jsonl` | `manual` | 2 問目を `"mushrooms, olives"` で回答。`tool_use_result.answers` と `tool_result.content` に空白を含む文字列が残った。 |
| `claude/ask_user_question_other.jsonl` | `manual` | 選択肢にない `"green, but darker"` が回答としてそのまま届き、モデルは dark green と返答。 |
| `claude/ask_user_question_deny_message.jsonl` | `manual` | 拒否理由が `is_error:true` の `tool_result.content` にそのまま届いた。モデルは依頼どおり既定の色として blue を選んだ。 |

計画の `Write` は `assistant` の `tool_use.input.content` と成功時の `tool_use_result.content` に全文を載せた。
`Edit` は `tool_use.input` に置換前後の文字列、`tool_use_result` に編集前の `originalFile` と `structuredPatch` を載せた。
`ExitPlanMode` の `assistant.message.content[].input` と `can_use_tool.request.input` は同じ `plan` と `planFilePath` を持つ。
同じ `assistant` 行の `wire_tool_inputs[tool_use_id]` は `{}` だった。
計画ファイルは `/WORKSPACE/plans/` に作成された。本文を載せた `system` 通知や `assistant` のテキストブロックはなかった。
`deny.message` は `tool_result.content` にそのまま入り、`tool_use_result` は `Error: ` を先頭に付けた文字列になった。
最初の理由を受けて Claude は確認手順を `cat hello.txt` に変えた。2 回目も却下し、`tool_result` が届いてから `interrupt` で終了した。

承認画面の本文には、各 `ExitPlanMode` の `can_use_tool.request.input.plan` を使う。編集が入っても次の要求からその時点の全文を取得できる。
既定の計画ディレクトリでの追加試行は省いた。

複数選択は配列と `", "` で連結した文字列のどちらも受理された。アダプタからは選んだラベルを配列で渡せば、
`tool_use_result.answers` に個々のラベルが残る。`--permission-mode manual` の 4 本とも、`initialize` 応答の
`current_permission_mode` と `system/init` の `permissionMode` は `"default"` だった。
[Claude Agent SDK の応答形式](https://code.claude.com/docs/en/agent-sdk/user-input#response-format)

`claude/scenarios/recorded_2_1_347_plan_written_deny_message.jsonl` と
`claude/scenarios/recorded_2_1_347_ask_user_question_multi_array.jsonl` は、同名の実測フィクスチャから権限要求、
応答、ツール結果を抜き出した偽プロバイダ用シナリオ。起動のハンドシェイクと終了には合成フレームを使う。

### その他の出力（無視してよいもの）

`system/hook_started`、`system/hook_response`、`system/thinking_tokens`、`system/permission_denied`
（stdio ツールなし時のみ）。未知の `type` / `subtype` は今後も増えうる。

---

## Wire notes: Codex app-server 0.173.0（stdio JSON-RPC）

### 共通の形

- 1 行 1 JSON。**`"jsonrpc":"2.0"` フィールドはサーバーのどのメッセージにも付かない**。dgc も付けずに送り、受理された。
- 要求: `{"method":"..","id":<int>,"params":{..}}`、応答: `{"id":<int>,"result":{..}}` または
  `{"error":{"code":-32600,"message":".."},"id":<int>}`、通知: `{"method":"..","params":{..},"emittedAtMs":<int>}`
  （**`emittedAtMs` は params の外、トップレベル**。付かない通知もある）。
- サーバー → dgc の要求（承認）も `{"method":"..","id":0,"params":{..}}`。**サーバー要求の id は 0 から始まる別の番号空間**で、
  dgc 自身の要求 id と衝突しうる。`method` の有無で区別すること（`method` あり + `id` あり = サーバー要求、
  `method` なし + `id` あり = dgc の要求への応答）。

### ハンドシェイク

1. dgc → `{"method":"initialize","id":1,"params":{"clientInfo":{"name":"dgc","title":"dgc","version":"0.1.0"}}}`
   （`title` は任意、`name`/`version` 必須）
2. サーバー → `{"id":1,"result":{"userAgent":"dgc/0.173.0 (...) (dgc; 0.1.0)","codexHome":"/home/USER/.codex","platformFamily":"unix","platformOs":"linux"}}`。
   `userAgent` に CLI バージョン `0.173.0` が入る。
3. dgc → `{"method":"initialized"}`（params なし）
4. この直後、要求していない通知が来うる: `configWarning`（ユーザー設定の警告）、`remoteControl/status/changed`。無視可。

### thread/start

dgc → `{"method":"thread/start","id":2,"params":{"cwd":"/WORKSPACE","approvalPolicy":"on-request","sandbox":"workspace-write","model":"gpt-6-luna"}}`

- `approvalPolicy`: `"untrusted"|"on-request"|"never"`（または granular オブジェクト）。`sandbox`: `"read-only"|"workspace-write"|"danger-full-access"`。
- 応答 `result`: `thread{id, sessionId(=id), cwd, model, status{type:"idle"}, path, cliVersion:"0.173.0", originator:"dgc", source:"vscode", turns:[], ...}`、
  加えて `model`, `modelProvider:"openai"`, `approvalPolicy`, `approvalsReviewer:"user"`, `sandbox`（**応答では
  オブジェクト** `{"type":"workspaceWrite","writableRoots":[],"networkAccess":true,...}` / `{"type":"readOnly",...}`）,
  `reasoningEffort`（ユーザー設定由来）、`serviceTier`（文字列は `"TIER"` に伏せ字）、`cwd`、`instructionSources` など。
- 続いて通知 `thread/started {thread}`、`warning {threadId, message}`（設定警告）、`mcpServer/startupStatus/updated`
  （ユーザーの MCP サーバーの起動状況。`status: starting|ready|failed`）。
- 不正なモデル名での `thread/start` 成功は 0.172.0 で観測した。

### turn/start とターン終了

dgc → `{"method":"turn/start","id":3,"params":{"threadId":"..","input":[{"type":"text","text":".."}],"effort":"low"}}`
（`effort` は任意。記録ではユーザー設定の `xhigh` を避けるため付けた）

応答 `{"id":3,"result":{"turn":{"id":"<turnId>","rootTurnId":"<turnId>","items":[],"itemsView":"notLoaded","status":"inProgress","error":null,...}}}`。
応答は即時で、ターンは非同期に進む。通知の順序（`simple_turn.jsonl`）:

1. `thread/status/changed {threadId, status:{type:"active",activeFlags:[]}}`
2. `turn/started {threadId, turn{id, status:"inProgress", ...}}`
3. （ユーザーのフック: `hook/started` / `hook/completed`。無視可。`account/updated {authMode, planType, reason}` も来る）
4. `item/started` / `item/completed` で `item.type:"userMessage"`（送ったテキスト）
5. `item/started {item:{type:"agentMessage",id:"msg_..",text:"",phase:"final_answer",...}, threadId, turnId, startedAtMs}`
6. `item/agentMessage/delta {threadId, turnId, itemId, delta:"pong"}`（0 回以上）
7. `item/completed {item:{type:"agentMessage",id,text:"pong",...}, threadId, turnId, completedAtMs}`
8. `thread/tokenUsage/updated {threadId, turnId, tokenUsage:{total:{totalTokens,inputTokens,cachedInputTokens,cacheWriteInputTokens,outputTokens,reasoningOutputTokens}, last:{同形}, modelContextWindow}}`
   — **使用量はここで来る**（`turn/completed` には含まれない）。モデル応答ごとに出る。
9. `account/rateLimits/updated`（下記）
10. `thread/status/changed {status:{type:"idle"}}`
11. **`turn/completed {threadId, turn:{id, status, error, items, itemsView, startedAt, completedAt, durationMs}}` がターン終了の合図**。
    `turn.status`: `"completed"` / `"interrupted"`（中断）/ `"failed"`（`turn.error` にエラー）。
    正常完了では `itemsView:"summary"` で `items` に agentMessage が入るが、中断・失敗では `itemsView:"notLoaded"`, `items:[]`
    （中断は `interrupt.jsonl`、失敗は 0.172.0 の不正モデル記録）。**アダプタは `turn/completed` の `items` に依存しないこと**
    （本文は `item/*` 通知から組み立てる）。

コマンド実行は `item.type:"commandExecution"`（`command:"/usr/bin/bash -lc 'touch hello.txt'"`, `cwd`, `status:"inProgress"→"completed"`,
`exitCode`, `aggregatedOutput`, `commandActions`）、ファイル変更は `item.type:"fileChange"`
（`changes:[{"path":"/WORKSPACE/hello.txt","kind":{"type":"add"},"diff":"hi\n"}]`, `status:"inProgress"→"declined"` 等）。

### 承認要求

**いつ出るか（実測）**:
- `on-request` + `workspace-write`: ワークスペース内の `touch` は承認なしでサンドボックス内実行された（`command_on_request_no_approval.jsonl`）。
- `untrusted` + `workspace-write`: 同じコマンドで `item/commandExecution/requestApproval` が出た。
- `on-request` または `untrusted` + `read-only`: apply_patch によるファイル作成で `item/fileChange/requestApproval` が出た。

コマンド（サーバー → dgc）:

```
{"method":"item/commandExecution/requestApproval","id":0,"params":{"kind":"command",
  "threadId":"..","turnId":"..","itemId":"exec-7acf..","startedAtMs":1796219649830,"environmentId":"local",
  "command":"/usr/bin/bash -lc 'touch hello.txt'","cwd":"/WORKSPACE",
  "commandActions":[{"type":"unknown","command":"touch hello.txt"}],
  "proposedExecpolicyAmendment":["touch","hello.txt"],
  "availableDecisions":["accept",{"acceptWithExecpolicyAmendment":{"execpolicy_amendment":["touch","hello.txt"]}},"cancel"]}}
```

直前に `thread/status/changed {status:{type:"active",activeFlags:["waitingOnApproval"]}}` と
同じ `itemId` の `item/started`（commandExecution）が来る。

ファイル変更（サーバー → dgc）:

```
{"method":"item/fileChange/requestApproval","id":0,"params":{"threadId":"..","turnId":"..","itemId":"exec-d963..","startedAtMs":1796219655330,"reason":null,"grantRoot":null}}
```

**差分は params に入らない**。直前の `item/started`（`item.type:"fileChange"`、同じ `itemId`）の `changes` から取る。
`availableDecisions` もこちらには付かない。
0.173.0 のコマンド要求で提示されたのは `accept`、`acceptWithExecpolicyAmendment`、`cancel`。
ファイル変更では両ポリシーとも一覧がなく、`decline` を送ると `item/completed` は `declined` になった。

応答（dgc → サーバー、`id` はサーバー要求の id）: `{"id":0,"result":{"decision":"accept"}}` / `{"id":0,"result":{"decision":"decline"}}`。
その後 `serverRequest/resolved {threadId, requestId:0}` → `thread/status/changed {activeFlags:[]}` → `item/completed`
（accept なら commandExecution `status:"completed"`、decline なら fileChange `status:"declined"`）。
decline 後もターンは続き、モデルが返答して `turn/completed status:"completed"` で終わる。

### MCP elicitation（合成）

Codex CLI 0.172.0 の `codex app-server generate-json-schema` で生成した
`McpServerElicitationRequestParams` と `McpServerElicitationRequestResponse` に基づく。
`mcpServer/elicitation/request` は `threadId` と `serverName` が必須で、
`turnId` と `environmentId` は省略または null にできる。フォームは `message` と
`requestedSchema` を持ち、URL 型は `message`、`url`、`elicitationId` を持つ。
通常フォームの `mode` は `form`。生成スキーマには拡張フォームの
`openai/form`、`openaiForm` もある。応答の `action` は `accept`、`decline`、
`cancel` のいずれかで、入力を送らない応答の `content` は null。
2026-11-27 に参照。[Codex App Server の MCP elicitation](https://learn.chatgpt.com/docs/app-server#mcp-server-elicitation-requests)

Codex のツール承認は通常フォームとして送られ、`requestedSchema`
は `{"type":"object","properties":{}}`、`_meta.codex_approval_kind` は
`mcp_tool_call`。`_meta.tool_name` がツール名、任意の `_meta.tool_params`
が引数を示す。Codex が設定する `serverName` と合わせ、これらを権限要求の要約に使う。
ツール名や引数のメタデータは第三者の MCP サーバーが影響を与え得る情報で、
`accept` を返すにはユーザーの許可が必要。`codex_requires_user_input` が true の要求と、フィールドのある要求は
入力として扱う。2026-11-27 に参照。[Codex 0.172.0 の承認要求生成](https://github.com/openai/codex/blob/rust-v0.172.0/codex-rs/core/src/mcp_tool_call.rs#L2391-L2426) [承認メタデータの定義](https://github.com/openai/codex/blob/rust-v0.172.0/codex-rs/protocol/src/mcp_approval_meta.rs)

`mcp_elicitation_*.jsonl` はこのスキーマと公式ソースに基づく合成シナリオ。
dgc と別の MCP サーバーの承認、ユーザーによる拒否、中断・終了による取り消し、
入力フォームの拒否、および要約と元データの上限を検証する。

### 中断

dgc → `{"method":"turn/interrupt","id":4,"params":{"threadId":"..","turnId":".."}}`
→ `{"id":4,"result":{}}` → `thread/status/changed {idle}` → `turn/completed {turn:{status:"interrupted","items":[],"error":null,...}}`。
0.173.0 の記録では、中断要求から 30.285 ms で応答、30.586 ms で `turn/completed` が届いた。
応答から完了まで item の delta と `item/completed` は 0 件だった。
アダプタは応答を適用する際に受信済みの delta を部分テキストとして発行する。
`turn/completed` までの後続通知は対象の `turnId` で抑制される。
アクティブなターンが無いときは `{"error":{"code":-32600,"message":"no active turn to interrupt"},"id":4}`。

`turn/interrupt` 前後のイベント順序は、Codex CLI 0.172.0 の wire 記録から組み立てた
次の合成シナリオで確認する。エラーの再現には `-32603` を使う。

- `codex/scenarios/interrupt_error_after_turn_completed.jsonl` はエラー応答より先に完了通知が届く順序を再現する。
- `codex/scenarios/interrupt_error_while_turn_running.jsonl` はエラー応答が先に届く順序を再現し、steer を合図に完了を通知する。
- `codex/scenarios/interrupt_error_with_pending_approval.jsonl` は中断 RPC の前に承認の `cancel` を 1 回受信することを確認する。完了通知は中断後の steer まで待つ。
- `codex/scenarios/interrupt_error_with_buffered_approval.jsonl` は actor が中断処理中に受け取った承認が、取り消された後に一覧へ出ないことを確認する。中断エラー後の新規承認は通常どおり提示される。
- `codex/scenarios/interrupt_replies_after_turn_completed.jsonl` は完了通知が `{}` と `-32600` の応答に先行する順序を再現する。中断したターンの完了は記録せず、次のターンは実際の完了まで続く。
- `codex/scenarios/interrupt_idle_skip.jsonl` は、自然完了を適用した行のエラーがチャネルの最後の枠を使い、完了の発行が止まるケースを再現する。割り込み送信で旧完了を失効させ、次のターンが自身の完了で `Idle` になることを確認する。

### Steer

dgc → `{"method":"turn/steer","id":4,"params":{"threadId":"..","expectedTurnId":"<現ターン id>","input":[{"type":"text","text":".."}]}}`
→ `{"id":4,"result":{"turnId":"<同じターン id>"}}`。

`steer.jsonl` の順序: 旧 agentMessage の `item/started` → delta 2 個 → `turn/steer` 送信 →
steer の応答 `{turnId}` → **応答の後も旧 item の delta が続く**（9 個）→ `thread/tokenUsage/updated` 等 →
追加入力が新しい `userMessage` item → 新しい `agentMessage` item → 新 item だけの `item/completed`。
**旧 item には `item/completed` が来ない**。steer 応答で旧 item のストリームが止まると仮定せず、delta は `itemId` ごとに束ね、
旧 item は完了通知なしで終わるものとして扱うこと。`turn/completed` は 1 回だけで、
`turn.id` は元のまま。アクティブなターンが無いときは `{"error":{"code":-32600,"message":"no active turn to steer"},"id":3}`。

### Resume

新しいプロセスで initialize → initialized の後:

dgc → `{"method":"thread/resume","id":2,"params":{"threadId":"..","model":"gpt-6-luna"}}`
→ `{"id":2,"result":{"thread":{"id":<同じ id>,...,"turns":[..]},"approvalPolicy":"on-request","sandbox":{"type":"workspaceWrite",..},...}}`。
approvalPolicy / sandbox を渡さなくても元の thread の値が復元された。続けて `thread/tokenUsage/updated`
（前回までの累計）、`thread/goal/cleared` が来る。その後は同じ `threadId` に `turn/start` で文脈付きのターンになる。

- `excludeTurns` を付けないと `deprecationNotice {"summary":"Full-history hydration is deprecated for paginated threads; use `excludeTurns: true` ..."}` が出る。
- `excludeTurns: true` を付けると deprecationNotice は出ず、`thread.turns` は空（`resume_exclude_turns.jsonl`）。
  追加試行ではアダプタと同様に `approvalPolicy: "on-request"`、`sandbox: "workspace-write"` も指定した。
  再開要求から 290.526 ms で `thread/resume` 応答、291.254 ms で同じ thread ID に `turn/start` を送信し、
  5,319.376 ms で `turn/completed {status:"completed"}` を受信した。返答は `BLUEFISH` だった。

### エラー

0.173.0 の `error.jsonl` は、アクティブなターンがない状態での `turn/steer` と `turn/interrupt`、
不正なスレッド ID での `turn/start` を収録する。すべて `-32600`。無効な `turn/start` は
RPC 入力検証で拒否され、ターン通知は出なかった。

0.172.0 の不正モデル記録では `thread/start` と `turn/start` に成功し、ターン中に次の出力があった。
`scenarios/error.jsonl` はこの旧記録に基づく。
1. `warning {"message":"Model metadata for `no-such-model-dgc` not found. ..."}`（turn/start 直後）
2. `thread/status/changed {status:{type:"systemError"}}`
3. `error {"error":{"message":"The 'no-such-model-dgc' model is not supported when using Codex with a ChatGPT account.","codexErrorInfo":"modelNotFound","additionalDetails":null,"misalignment":null},"willRetry":false,"threadId":"..","turnId":".."}`
4. `turn/completed {turn:{status:"failed","error":{<3 と同じ error オブジェクト>}}}`

stderr にはモデルエラーは出ない。stderr には tracing ログ（ANSI カラー付き。パイプでも色コードが入る）で
設定警告や MCP 接続失敗が出るだけ。プロセスはエラー後も生きており、stdin を閉じると終了コード 0。

### レート制限

```
{"method":"account/rateLimits/updated","params":{"rateLimits":{"limitId":"codex","limitName":null,"normalModelSlug":null,
  "primary":{"usedPercent":50,"windowDurationMins":10080,"resetsAt":1700000000},"secondary":null,
  "credits":{"hasCredits":false,"unlimited":false,"balance":"0"},"individualLimit":null,"spendControlReached":null,
  "planType":"PLAN","rateLimitReachedType":null}},"emittedAtMs":..}
```

制限に達していなくてもモデル応答ごとに出る（`thread/tokenUsage/updated` の直後）。`balance` は文字列または null。
観測した `rateLimitReachedType` は `null` のみで、上限到達時の実際の通知は**未観測**。dgc は、Codex CLI 0.172.0 の
app-server 生成スキーマに基づき、次のどちらかで `rate_limited` を記録する。

- `ErrorNotification` の `params.error.codexErrorInfo` が `usageLimitExceeded` または `rateLimitExceeded` で、
  `willRetry` が false または省略されている。再試行するエラーはデバッグログのみ。
- `AccountRateLimitsUpdatedNotification` の `params.rateLimits.rateLimitReachedType` が非 null の列挙値。
  `primary` と `secondary` のうち `usedPercent >= 100` のウィンドウを優先し、その中で最も早い整数の `resetsAt` を記録する。
  どちらも 100% 未満か未報告なら両方を対象とする。`individualLimit` は対象外。

該当する列挙値を理由とし、`rateLimitReachedType: null` の通知は無視する。到達ケースは
`codex/scenarios/rate_limited_*.jsonl` の合成シナリオで検証する。

両プロバイダとも、`reason` の `[A-Za-z0-9_]` 以外の文字は `_` に置換し、先頭 48 文字を記録する。

---

## 計画の「予想」との対照

### Claude

| 予想 | 結果 |
|---|---|
| 起動フラグ `-p --input-format stream-json --output-format stream-json --verbose --permission-prompt-tool stdio [--model] [--permission-mode] [--resume]` | 確認（`--permission-mode` は未使用）。`--permission-prompt-tool stdio` は help に無いが**必須** |
| `control_request` `initialize` | 確認。応答より前に SessionStart フックの system 行が出る |
| ユーザー入力 `{"type":"user","message":{"role":"user","content":[{"type":"text",..}]}}` | 確認（`parent_tool_use_id:null`, `session_id:""` を付けて送った。省略形は未確認） |
| 中断 `control_request` `interrupt` | 確認。応答 `{"still_queued":[]}`、続いて `[Request interrupted by user]` の user 行と `result`（`error_during_execution`, `is_error:true`） |
| 権限応答 allow `{"behavior":"allow","updatedInput":..}` / deny `{"behavior":"deny","message":..}` | 確認 |
| `system/init`（`session_id`） | 確認。ただし**ターンごとに出る** |
| `assistant` | 確認。content ブロックごとに 1 行 |
| `user`（tool_result） | 確認。中断時はテキストの user 行も出る |
| `result`（`usage`, `is_error`） | 確認。2.1.332 の不正モデル記録では `subtype:"success"` かつ `is_error:true` |
| `control_request{subtype:"can_use_tool", tool_name, input}` | 確認。`request` の中に入る。`tool_use_id`, `permission_suggestions`, `blocked_path` 等も付く |
| レート制限（形式未確認） | `rate_limit_event` として毎回出る。制限到達時の値は未観測 |
| resume | `--resume` で同じ `session_id` が継続 |
| 未ログインエラー | 未記録（方針によりログアウトしない） |

### Codex

| 予想 | 結果 |
|---|---|
| `initialize{clientInfo:{name:"dgc",version}}` → `initialized` | 確認。`jsonrpc` フィールド不要・サーバーも付けない |
| `thread/start{cwd, model?, approvalPolicy, sandbox}` → `result.thread.id` | 確認。応答の `sandbox` はオブジェクト形 |
| `turn/start{threadId, input:[{type:"text",text}]}` → `result.turn.id` | 確認 |
| `turn/steer{threadId, expectedTurnId, input}` | 確認。応答 `{turnId}`、同一ターン内で継続 |
| `turn/interrupt{threadId, turnId}` | 確認。応答 `{}`、`turn/completed` が `status:"interrupted"` |
| `item/commandExecution/requestApproval` → `{decision:"accept"}` | 確認（`untrusted` policy で発生。`on-request`+`workspace-write` では発生せず） |
| `item/fileChange/requestApproval` → `{decision:"decline"}` | 確認（`on-request`+`read-only` で発生）。差分は params に無く item/started 側 |
| `item/permissions/requestApproval` → `{permissions, scope}` | **未記録**（2026-11-26 にスキーマ `PermissionsRequestApprovalParams`/`Response` から実装）。params は `{threadId, turnId, itemId, cwd, reason?, permissions:{fileSystem?:{read?,write?,entries?}, network?:{enabled?}}, startedAtMs}`、応答は `{permissions:<許可するプロファイル>, scope:"turn"\|"session"}`。合成シナリオ `scenarios/permissions_approval_{session,deny}.jsonl` |
| 決定値 `accept|acceptForSession|decline|cancel` | スキーマ上は存在。ただし記録したコマンド承認の `availableDecisions` は `accept`, `acceptWithExecpolicyAmendment`, `cancel` のみで、**`decline` と `acceptForSession` は提示されなかった**。コマンドへの `decline`、および `acceptForSession` は未検証 |
| 通知 `turn/started`, `item/agentMessage/delta`, `item/started`, `item/completed`, `turn/completed`, `error`, `account/rateLimits/updated` | すべて確認。`account/rateLimits/updated` は毎応答出る。使用量は `thread/tokenUsage/updated` |
| サーバー要求 id | 予想に記載なし。**0 から始まり dgc の要求 id と番号空間が別** |
| `thread/resume{threadId}` | 確認。`excludeTurns:true` 推奨（無いと deprecationNotice） |

## M18 Codex 対話

`codex/scenarios/interactive.jsonl` は 0.173.0 の開始手順と
[App Server](https://learn.chatgpt.com/docs/app-server)、
[質問の型](https://github.com/openai/codex/blob/main/codex-rs/protocol/src/request_user_input.rs)
に基づく合成シナリオ。effort、計画、途中報告、秘密入力拒否、通常の単一選択、最終応答を確認する。
実サービスでの追加計測は未実施。
