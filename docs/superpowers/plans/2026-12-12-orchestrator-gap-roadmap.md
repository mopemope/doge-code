# オーケストレーター不足機能の実装計画（2026-12-12 調査）

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking. Codex など superpowers が無い環境では、各パッケージを推奨順に実行し、完了ごとに `docs/orchestrator/PROGRESS.md` を更新してコミットする。

**Goal:** フェーズ A 完了後の dgc に残る不足を、製品の優先順位（セキュリティ不変条件 → 権限中継の正しさ → 復旧 → 使い勝手）で作業パッケージ（WP）に分け、着手順・受け入れ条件・影響範囲・検証方法を決める。

**Architecture:** 各 WP は独立した PR にする。この文書で決めるのは、全体の順序と各 WP の受け入れ条件。タスク単位の計画は WP の着手時に `docs/superpowers/plans/` に追加する（M0〜M6 と同じ運用）。ただし最初に着手する WP1 は、この文書にタスクまで書く。

**Tech Stack:** 既存の crate のみ。新しい依存が必要な WP は、その計画で理由を PROGRESS「決定事項」に記録してから追加する。

**Spec:**
- `docs/superpowers/specs/2026-11-25-orchestrator-design.md`（§2 目標、§9 セキュリティ要件、§10 マイルストーン）
- `docs/orchestrator/improvements.md`（2026-12-02 の監査）
- PROGRESS「決定事項」

## 調査の方法

2026-12-12 に develop `d9ba23e` を対象に、読み取りのみの調査を 3 本並行で行った。

1. **プロバイダとの対話:** Claude の control protocol と Codex app-server の server→client 要求。公式ドキュメントと記録済みの fixture を照合した。
2. **長期運用・復旧・規模:** improvements.md の再検証と計測。計測は一時的な `DGC_STATE_ROOT` と偽プロバイダで行った。
3. **日常の並列作業の流れ:** 準備 → 起動 → 監視 → 操作 → 結果確認 → 統合 → 掃除 → MCP → 別端末。

補足:
- 実プロバイダは起動していない。
- 手元の CLI は Claude Code 2.1.346 と codex-cli 0.177.3。wire の記録は 2.1.334 と 0.173.0 のもの（`provider/resolve.rs:26-28`）。
- 行番号は `d9ba23e` 時点のもの。着手時にコードで確かめる。
- 「要実機」は実プロバイダでの確認が必要な項目を指す。

## 結論

フェーズ A の目標（設計 §2）は満たしている。Claude と Codex を並列に監督し、権限要求をユーザーへ中継し、正常停止と再起動から復旧できる。ただし、製品の優先順位の上位に当たる不足が見つかった。

1. **セキュリティ不変条件の穴**
   - **plan モード:** Claude の `plan` モードでは、auto mode が使える構成（Haiku 5.5 など）だと、計画中のシェルコマンドを Claude 側の分類器が承認し、dgc の権限中継を通らない。
     - dgc は `plan` を自動承認モードとして扱っていない（`provider/claude.rs:113`）。そのため `warning:` も `[auto]` も出ない。
     - MCP の「子の自動承認は親が自動承認のときだけ」という規則（`agent.rs:821`）も素通りする。
     - README のプロファイル例 `[profiles.review]`（plan + haiku + mcp）がこの構成に当たる。
     - 2026-12-12 の実機記録（Claude Code 2.1.346）では、`EnterPlanMode` は問い合わせなしで受理された。default で起動したエージェントも自分で plan に入り、分類器の承認でコマンドを実行できる。つまり、dgc が監督するすべての Claude エージェントが対象になる。
   - **異常終了後の生存プロセス:** デーモンが異常終了（SIGKILL など）した後、生き残った監督下のプロセスが CLI 経由で新しいデーモンを自動起動できる。その接続はユーザー扱いになる。実測では、同じ呼び出しが FORBIDDEN（-32011）から成功に変わった。新しいデーモンは、このプロセスの環境変数と cwd を引き継ぐ。
2. **権限中継の正しさ**
   - `AskUserQuestion` を許可すると、元の入力がそのまま返る（`claude.rs:196-201,789-791`）。実機では「回答なし」として扱われたが、ユーザーは回答したつもりになり、回答を渡す手段がない。
   - `ExitPlanMode` の承認要求には計画本文が含まれない（2.1.346 の input は `{}`）。dgc の表示は 4 KiB で切られるため、読み切れない計画を承認できる。
   - Codex のネットワーク承認は、コマンドの承認として表示される。
3. **長期運用**
   - レコードが減らず、`agent.list` が 1 MiB を超えると `ls`・TUI・MCP が恒久的に失敗する。TUI が使えないと権限中継も止まる。実測ではエージェント 2,012 件で超過した。hourly スケジュール 1 本なら約 83 日、長い 1 行プロンプトのスケジュールなら 16 回の実行で超える。

使い勝手の WP は、並列作業を止める度合いで順位を付けた。その中で、マージ後のアーカイブに `--force` が要る問題を先頭に置く。作業を失う操作が毎回の手順になってしまうためである。

## 作業パッケージ一覧

推奨順は優先度の順と同じではない。WP5 はユーザーが 2026-12-07 に次の作業として選んだもので、計測でも早期の破綻が確認できたため、2 番目に置いた。

| 推奨順 | ID | 優先度 | 内容 | 要決定 | 要実機 |
|---|---|---|---|---|---|
| 1 | WP1 | P0 | Claude `plan` モードの分類器承認を止め、モードの遷移を追跡する | 方式 | はい |
| 2 | WP5 | P2 | タイトル長の上限、記録の削除、一覧のページング（improvements 高 1、実装済み） | 決定済み（保持期間は既定無効） | いいえ |
| 3 | WP2 | P0 | 異常終了後の生存プロセス（improvements 高 3 と今回の新しい知見） | cgroup＋記録で段階的（完了、PR #201） | はい |
| 4 | WP3 | P1 | `AskUserQuestion` と `ExitPlanMode` の正しい中継 | 決定済み（ダイアログで回答） | はい |
| 5 | WP4 | P1 | 権限表示の正確さ（ネットワーク承認、解消済みの要求、セッション許可の実効性） | なし | はい |
| 6 | WP6 | P2 | 権限待ち・完了の通知と未読表示（improvements 高 4） | 通知方式 | いいえ |
| 7 | WP7 | P2 | デーモンの効率と失敗の可視化（待機時 CPU、前方ページ、ディスク） | なし | いいえ |
| 8 | WP8 | P2 | 再起動とアップグレード（`resume --all`、drain 停止、設定の再読み込み、systemd の手順） | drain の既定 | いいえ |
| 9 | WP9 | P3 | マージ済みブランチを `--force` なしでアーカイブできるようにする | 統合先の既定 | いいえ |
| 10 | WP10 | P3 | 結果確認（`dgc diff`、`workspace path`、TUI の diff 表示） | TUI | いいえ |
| 11 | WP11 | P3 | 指定と起動の簡便化（ID の部分一致、絞り込み、`run --new-worktree`、ラベル） | なし | いいえ |
| 12 | WP12 | P3 | 待機と入力（`dgc wait`、MCP `wait_agents`、複数行の入力） | TUI の貼り付け規則 | いいえ |
| 13 | WP13 | P3 | 既存ブランチや PR からの worktree 作成 | なし | いいえ |
| 14 | WP14 | P3 | 使用量（トークン・コスト）の表示 | なし | いいえ |
| 15 | WP15 | P4 | MCP の拡張（子の worktree 分離、プロファイル指定） | 監督下 RPC の範囲 | はい |
| — | 保留 | — | フェーズ A の保留項目、フェーズ B の方式 | フェーズ B | — |

要実機の WP（WP1、WP3、WP4）は、着手前に現行の CLI で wire を記録し直し、検証済みバージョンを更新する（WP1 の Task 1）。

---

## WP1: Claude `plan` モードの分類器承認を止める（P0、タスク付き）

**状態:** 完了。[PR #199](https://github.com/mopemope/doge-code/pull/199) で 2026-12-12 にマージ。残る決定は下の「残る決定」を参照。

**問題**

公式ドキュメント（Agent SDK の permissions、permission-modes、settings リファレンス）による plan モードの扱いは次のとおり。

- auto mode が使える場合、`useAutoModeDuringPlan` が既定で有効になる。auto mode が使えるのは全プランで、Anthropic API なら Haiku 5.5、Sonnet 4.6 以降などのモデル。
- この設定が有効だと、plan 中のシェルコマンド、Web 取得、読み取り専用の MCP ツールのうち allow ルールに当たらないものは、`canUseTool` に届かない。分類器が承認か拒否を決める。
- `false` は `--settings` でも指定でき、そのときは組み込みの読み取り専用セット以外のコマンドがすべて権限要求になる。

dgc 側の状況は次のとおり。

- `EnterPlanMode` は `can_use_tool` を経由せずに受理される（2.1.346 で記録）。default で起動したセッションも同じ状態に入れる。
- dgc は `system/init` の `permissionMode` と、遷移を知らせる `system/status` を読んでいない（`claude.rs:1010-1026`）。

**方式（要決定）**

- **A（推奨。2026-12-12 にユーザーが選択）:** Claude の起動引数に常に `--settings '{"useAutoModeDuringPlan":false}'` を加える。
  - 明示した plan と、`EnterPlanMode` による途中の遷移の両方で、コマンドが中継に戻る。
  - plan の「読み取り中心のレビュー」という用途は保たれる。
  - ユーザーの設定ファイルは変更しない。
- **B:** `plan` を `AUTO_APPROVE_MODES` に入れる。
  - `warning:`、`[auto]` の表示と子の規則はそのまま効く。
  - ただし `EnterPlanMode` による途中の遷移は防げない。plan を手動承認で使う手段もなくなる。

どちらの方式でも、`system/init` と `system/status` の `permissionMode` を追跡し、自動承認系への遷移を表示する。plan で起動して `ExitPlanMode` を許可した後は `default` に戻った（2.1.346 で記録）。

**Files:**
- Modify: `crates/dgc-daemon/src/provider/claude.rs`（起動引数、`permissionMode` の追跡）
- Modify: `crates/dgc-daemon/src/provider/resolve.rs`、`README.md`（検証済みバージョン、plan の説明、プロファイル例の注記）
- Create（Task 1 で記録済み）: `crates/dgc-daemon/tests/fixtures/claude/{plan_mode_classifier,plan_mode_relayed,enter_plan_mode_classifier,enter_plan_mode_relayed,exit_plan_mode_allow}.jsonl`
- Create: 上の記録から作る `claude/scenarios/*.jsonl`（偽プロバイダ用）
- Test: Claude アダプタの既存テストファイル（着手時に名前を確認）

**Interfaces:**
- Produces: モードの変化を表す記録。既存の `NormalizedEvent` に収まるかを Task 2 で決める。新しい型にする場合は `PROTOCOL_VERSION` を上げる。

- [x] **Task 1: 現行 CLI で wire を記録し直す**（2026-12-12 完了。結果は fixtures README「Plan モードと分類器（2.1.346）」。期待どおり、設定なしでは分類器が承認し、`false` では `can_use_tool` が来た。既存シナリオの確認は Task 4 の実機確認で行う）
  - 条件: 使い捨てのリポジトリ（一時ディレクトリ）、最安のモデル（Claude は haiku、Codex は gpt-6-luna の low）、自動承認なし。
  - 記録する対象:
    1. Claude の `--permission-mode plan` で、読み取り専用ではないシェルコマンドを求めたとき。設定なしと `useAutoModeDuringPlan:false` の両方。
    2. `EnterPlanMode` と `ExitPlanMode` の `can_use_tool`、それぞれ許可した後の `permissionMode`。
    3. `AskUserQuestion` の `can_use_tool`。
    4. 2026-12-12 に Claude Code 2.1.346 の haiku を plan で起動し、使い捨てリポジトリの `.claude/settings.local.json` で再確認した。`{"useAutoModeDuringPlan":false}` とフラグなしで Bash の `can_use_tool` が届いた。ローカル設定を `true` にし、`--settings '{"useAutoModeDuringPlan":false}'` を付けた場合も届いた。2 回の記録は fixture に含めていない。公式資料では、ユーザー・ローカル・管理設定の有効な設定元のいずれか、または `--settings` の `false` で分類器の審査が止まる。[Claude Code の設定リファレンス](https://code.claude.com/docs/en/settings-reference#useautomodeduringplan)
  - 既存のシナリオが新しい版でも通るかを、fixtures README の再記録手順で確認する。対象は simple_turn、permission_allow/deny、interrupt、resume。
  - 期待:
    - 設定なしの plan では、権限要求が来ないままコマンドが実行または拒否される。
    - `false` を指定すると `can_use_tool` が来る。
    - 結果が違えば、方式を決め直す。
  - 結果を fixtures README と PROGRESS「検証記録」に書き、検証済みバージョンを更新する。
- [x] **Task 2: 失敗するテストを書く**
  - `claude_launch_disables_auto_mode_during_plan`: 方式 A の場合、起動引数に `--settings` と `{"useAutoModeDuringPlan":false}` が含まれることを確かめる。
  - `claude_records_permission_mode_change` は plan への遷移の記録と Bash の権限要求・拒否応答を確かめる。`claude_flags_auto_approve_mode_change` は `acceptEdits` への遷移が警告になることを確かめる。
  - 実行: `bash scripts/verify.sh test claude_launch_disables_auto_mode_during_plan`。期待: FAIL。
- [x] **Task 3: 実装する**
  - 起動引数を組み立てる箇所（`claude.rs:245` 付近）に `--settings` を加える。`--mcp-config` と同じく、ユーザーの既存設定は残す。
  - `permissionMode` の変化をイベントにする。自動承認系への変化は、`auto_approve` と同じ表示（`warning:`、`[auto]`）にする。
  - README の「Security properties and limits」と、plan の説明を更新する。
- [x] **Task 4: 検証してコミットする**（2026-12-12 完了。実機確認は PROGRESS「検証記録」）
  - `cargo fmt --all`、`bash scripts/verify.sh rust`、`bash scripts/verify.sh guidance` を実行する。
  - Task 1 の plan シナリオを dgc 経由の実機で確かめ直し、PROGRESS に記録する。
  - コミット: `fix(provider): relay Claude plan-mode commands instead of the auto-mode classifier`

**受け入れ条件**
- plan モードで、読み取り専用ではないシェルコマンドが dgc の権限要求になる（実機）。明示した plan と、default から `EnterPlanMode` で入った plan の両方で確認する。
- 自動承認系へのモードの遷移が表示される。

### 残る決定

`--mode` が省略された Claude 起動に明示的な `--permission-mode` を渡すかは、ユーザーの判断待ち。現在はリポジトリの `.claude/settings.json` の `permissions.defaultMode: acceptEdits` が適用されうる。dgc の警告は実際のモードを表示する。

---

## WP2: 異常終了後の生存プロセス（P0、improvements 高 3）

タスク単位の計画: [WP2 の計画](2026-12-13-wp2-survivor-containment.md)。収容方式はユーザーが 2026-12-13 に「cgroup＋記録で段階的」を選んだ。

**状態** 2026-12-13 実装済み、[PR #201](https://github.com/mopemope/doge-code/pull/201) で develop へマージ（`d5fc4ff`）。Linux の委譲済み cgroup v2 で実地確認を行った。生存ループからの自動起動は 0 件。端末から起動した後継デーモンが、ソケットの bind 前にループを止めた。運用上の限界は [README](../../../README.md#security-properties-and-limits)、検証は [PROGRESS](../../orchestrator/PROGRESS.md#検証記録) を参照。

**問題（対策前の実測）**
- SIGKILL の後、スクリプトの `sleep`、監視ループ、ターン中のプロバイダは systemd --user に引き取られて生き続けた。
- 約 2 秒後、監視ループ内の `dgc script ls` が新しいデーモンを自動起動した。それ以後、同じループの呼び出しは FORBIDDEN から成功に変わった。
- 新しいデーモンの cwd は、そのワークスペースだった。環境変数も、監督下プロセスのもの（PATH、NODE_OPTIONS など）を引き継いでおり、以後のすべてのプロバイダに渡る。
- 新しいデーモンは旧世代のプロセスを把握していない。`dgc resume` を実行すると、同じセッションのプロバイダが 2 つ並走した。
- 新しいデーモンを正常停止しても、旧世代は残った。

**設計**
1. **自動起動の制限（Linux と macOS）:** 監督下の環境では自動起動を拒否する。
   - 子に `DGC_SUPERVISED=1` を渡す。自動起動されるデーモンの cwd は `/`。Git の文脈や監督下の目印を継承から外す。
2. **世代の収容（Linux）:** 利用可能なら子をデーモン自身の cgroup 配下の世代別 cgroup に移す。起動時は `cgroup.kill` で前世代を止める。現世代と止められなかった前世代の cgroup を接続分類に使う。
3. **世代の記録（Linux と macOS）:** 0600 の世代ファイルに pid、開始時刻、pgid、エージェント ID を記録する。cgroup を利用できないときは同一性を確認したグループを止める。resume で旧プロバイダの生存を再確認する。

**受け入れ条件**
- 監督下のプロセスから自動起動できない（統合テスト）。
- Linux では、SIGKILL の後に起動したデーモンが旧世代のプロセスを止める。止められない環境（cgroup v2 の委譲がないなど）では、起動時に警告を出し、README に記載する。
- 生存プロセスがあるときの resume は二重起動しない。

**影響範囲:** `generation.rs`、`cgroup.rs`、`spawn_registry.rs`、`peer/linux.rs`、`server.rs`、`dgc-client/src/lib.rs`、`commands/daemon.rs`、`agent.rs`、README の「Security properties and limits」。

---

## WP3: `AskUserQuestion` と `ExitPlanMode` を正しく中継する（P1）

タスク単位の計画: [WP3 の計画](2026-12-15-wp3-question-plan-relay.md)。TUI はユーザーが 2026-12-15 に「ダイアログで回答」を選んだ。暫定段階は設けず、本対応から実装する。

**問題**
- **AskUserQuestion**
  - ダイアログには入力の JSON がそのまま表示される。
  - 許可すると、元の入力がそのまま `updatedInput` として返る（`claude.rs:196-201`）。2.1.346 の記録では、このときエージェントには「The user did not answer the questions.」が返った（回答の捏造にはならないが、ユーザーは回答したつもりになる）。
  - 公式ドキュメントでは、許可時の `updatedInput` は `{questions, answers}` で、`answers` は「質問文 → 選んだラベル」の対応。dgc の応答パラメータは `id` と `decision` だけで（`methods.rs:319-322`、`model.rs:84-89`）、回答を運べない。
- **ExitPlanMode**
  - 計画の本文は 4 KiB で切られる（`model.rs:238`、`event.rs:70-73`）。さらに 2.1.346 の記録では `ExitPlanMode` の input は `{}` で、計画本文を含まない（本文は直前の assistant 出力か `~/.claude/plans/` のファイルにある）。
  - 却下に理由を付けられない。拒否の文言は固定（`claude.rs:203-208`）。

**段階**
1. **暫定（WP1 と同じ PR でもよい）:**
   - `AskUserQuestion` への Allow と AllowForSession を、デーモンで `INVALID_PARAMS` にして案内文を返す。
   - Deny の固定文を「質問を平文で書き直してほしい」と読める文にする。
2. **本対応:**
   - **プロトコル:** `PermissionKind::Question` を追加する。`PermissionRespondParams` に `answers`（質問文 → ラベルまたは自由入力）と任意の `message` を加え、プロトコルの版を上げる。
   - **CLI:** `dgc permit answer ID --choice ...` を追加する。
   - **TUI:** 質問ごとに選択肢と「その他」の自由入力欄を出す。
   - **ExitPlanMode:** input に計画本文がないため、何を計画として表示するか（直前の assistant 出力か、`tool_use_result.filePath` のファイルか）を実機記録で決める。表示する本文は上限付き（例: 64 KiB）で全文にし、`seen_end` を全文に対して適用する。拒否には `message` を付けられるようにする。

**受け入れ条件**
- 回答を選ばずに `AskUserQuestion` を許可できない。
- CLI と TUI で選んだ回答が `answers` として届く（実機）。
- 計画は全文を読み切った後でないと承認できない。

**要決定:** 権限ダイアログへの入力欄の追加は、「TUI permission safety」の変更に当たる。案は、arming と `seen_end` を回答欄にも適用し、回答を確定するキーを `a` とは別にするもの。PROGRESS で決める。

**影響範囲:** `dgc-protocol`（`model.rs`、`methods.rs`、`PROTOCOL_VERSION`）、`provider/claude.rs`、`agent.rs`（応答の検証）、`commands/permit.rs`、`tui/{permission,layout,update,render}.rs`、README。

---

## WP4: 権限表示の正確さ（P1）

**問題と対応**
- **Codex のネットワーク承認:** `networkApprovalContext` 付きの承認は、ホストへのネットワークアクセスの承認である。dgc はこれをコマンドとして要約している（`codex.rs:1470-1476`）。要約を `network: <protocol> <host>[:port]` にし、`reason` も表示する。
- **解消済みの要求:** Codex の `serverRequest/resolved` を処理していない。Codex 側で解消された要求が一覧に残るので、受け取ったら Cancelled にする。
- **「セッション中は許可」の実効性:** Claude では毎回 1 回限りの allow になる（`claude.rs:789`）。Codex でも、`acceptForSession` が提示されていなければ `accept` に落ちる（`codex.rs:404-411`）。
  - 承認が増える側へのずれなので安全側ではあるが、表示が実際と合わない。
  - `PendingPermission` に `session_scope: bool` を加える。false の要求では TUI に `s` を出さず、CLI の `--session` はエラーにする。
- **黙って断られる要求:** Claude で `can_use_tool` 以外の control_request を断るときも、ユーザー向けのイベントを出す。文言は Codex の elicitation を拒否するときと同じ固定文にする。

**受け入れ条件**
- 各要求の要約が、承認する対象（コマンド、ファイル、ネットワークの宛先）を表す。
- 解消済みの要求が一覧に残らない。
- `s` は、実際にセッション単位で効く要求にだけ表示される。
- ネットワーク承認は、実機で記録してから実装する。記録できない場合は、合成シナリオに synthetic と明記する。

**影響範囲:** `provider/codex.rs`、`provider/claude.rs`、`dgc-protocol/src/model.rs`、`commands/permit.rs`、`tui/`、fixtures。

---

## WP5: タイトル長の上限、記録の削除、一覧のページング（P2、improvements 高 1）

**状態** 完了。[PR #200](https://github.com/mopemope/doge-code/pull/200) で 2026-12-13 にマージ（Task 1〜4）。最終仕様と検証項目は [WP5 の計画](2026-12-12-wp5-agent-purge-list-paging.md) を参照。

**調査時点の問題（実測）**
- `agent.list` 上のエージェント 1 件の大きさは、手動 run で 442 B、hourly スケジュール（100 文字のプロンプト）で約 525 B。
- 2,012 件で応答が 1,056,220 B になり、`ls` と `ls --all` が「daemon sent a line longer than 1048576 bytes」で失敗した。
- スケジュールで作ったエージェントは archived にならず、stopped のまま既定の一覧に出続ける。
- スケジュールのタイトルは切り詰めていない（`schedule/manager.rs:581-585`）。デーモン側にも長さの上限がない。プロンプトの上限が 64 KiB なので、最悪 16 回の実行で `ls` が壊れる。
- `store.rs:201` の `remove_agent` は本番コードで使われていない。
- MCP `list_agents` はアーカイブ済みも含めて全件を取得する（`mcp/tools.rs:360-362`）。

**実装**
1. タイトルは UTF-8 の文字境界で 256 B に切り、作成時のラベルは件数・キー長・値長を検証する。既存タイトルの切り詰めは取得・一覧の応答に適用する。
2. `agent.list` は `workspace_id`、`descendants_of`、`after`、`limit` を受け取り、768 KiB を目安に `next` で続きを返す。CLI と TUI は全ページを取得する。MCP はアーカイブ済みも含む呼び出し元の子孫を取得する。
3. ユーザー専用の `agent.purge` を `dgc purge ID...` と `dgc purge --archived-before DURATION` で呼び出せる。対象はアーカイブ済みの記録と状態ファイル。プレビューには `--dry-run` を使う。
4. 未設定で無効の `archived_retention_days` を追加する。設定時には起動時と毎時、アーカイブ日時から保持期間を計算して purge する。
5. 新規エージェント用スケジュールの `--archive-when-done` を指定すると、正常に停止した実行を自動でアーカイブする。既定では停止した記録が一覧に残る。失敗・中断した実行も確認用に残す。

**受け入れ条件**
- アーカイブ済み 1 万件と長いタイトルがあっても、`ls`、TUI、MCP が動く（テストで件数を作って確かめる）。
- purge は archived 以外を消さず、シンボリックリンクを辿らない。
- 監督下の接続からは purge できない。
- purge と同時に走る create、schedule の tick、resume が、削除中のレコードを作り直さない。

**影響範囲:** `dgc-protocol`（`methods.rs`、版）、`server/handlers.rs`、`server/authorization.rs`、`store.rs`、`agent.rs`、`schedule/manager.rs`、`commands/agent.rs`、`tui/`、`mcp/tools.rs`、README。

---

## WP6: 権限待ち・完了の通知と未読表示（P2、improvements 高 4）

**問題**
- 待ち状態の表示は、件数と `!` だけ（`tui/render.rs:441`）。ベル、OSC の通知、通知フックはない。
- Agent には `updated_at` がない（`model.rs:122-143`）。そのため、完了したばかりの idle と以前からの idle を区別できない。
- 権限待ちのスケジュールエージェントがあると、以後の実行は `previous_run_active` で黙ってスキップされ続ける（`schedule/manager.rs:566-572`）。

**設計**
- **TUI:**
  - 権限要求の発生時と、ターンの完了・失敗時に、ベルと OSC 9/777 を出す（設定で無効にできる）。
  - 未読のマーカーを付け、次の要対応エージェントへ移動するキー（例: `u`）を加える。
- **`notify_command`:** `config.toml` で明示的に設定した場合だけ使う。
  - 引数に渡すのは、エージェント ID、種別、状態だけ。本文は渡さない（tracing の不変条件と同じ扱い）。
  - `spawn_registry` 経由で起動し、時間制限を付ける。
- **プロトコル:** `Agent.updated_at` を追加し、版を上げる。
- **スケジュール:** スキップを通知の対象にする。

**受け入れ条件**
- 本文が通知の経路に出ない。`check-sensitive-logging.py` の検査対象に含める。
- 通知コマンドが遅い、失敗する、大量に呼ばれる場合でも、デーモンと権限中継が止まらない。
- TUI のキーの追加を README に書き、スクリーンショットを添える。

**要決定:** TUI のベルを既定で有効にするか。`notify_command` を採用するか。

---

## WP7: デーモンの効率と失敗の可視化（P2）

**問題（実測、release ビルド）**
- **待機中の CPU:** 何もしていないデーモンが 1 コアの約 3.0% を使い、read syscall が毎秒約 8,900 回発生する。ほぼ全量が、孤児回収の走査（`spawn_registry/linux.rs:15,77-91`）によるもの。この走査は 100 ms ごとに /proc を 256 件ずつ読む。
- **前方ページ（improvements 高 5）:**
  - 31 MiB のログ（77k イベント）で、末尾の前方 1 ページの読み出しに 38 ms かかる。`since_seq` が末尾と同じで結果が空の場合も同じ 38 ms で、その間ログのロックを保持する。
  - `dgc logs` で全件を読むと 2.0 秒（デーモンの CPU 時間 1.69 秒）。
  - 原因は `events_log.rs:358-390` が先頭から全行を JSON 解析すること。`handlers.rs:266` は spawn_blocking を使っていない。
- **ディスク:**
  - 本番コードが削除するファイルは、ソケットと一時ファイルだけ。
  - エージェントごとにイベントが最大 64 MiB、スクリプトごとにログが 16 MiB 残る。
  - 追記に失敗しても warn を出すだけで、ブロードキャストもしない（`agent.rs:495-498`）。
- **ロック:** `live` のロックを保持したまま fsync している（`agent.rs:893-914,1059-1071`）。

**設計**
- 孤児回収の走査は、SIGCHLD を受けたとき、または長い間隔（秒単位）のときだけ行う。正常停止時の回収（`STOP_POLL`）は今のまま。
- 前方ページの読み出し:
  - `since_seq >= last_seq` なら、すぐ空を返す。
  - ローテーション済みのファイルは、最後の seq で読み飛ばす。
  - 先に seq だけを解析し、ブロッキング処理は spawn_blocking に移す。
- 追記に失敗したら、エージェントを Failed にして通知する（WP6 の通知を使う）。
- `daemon status` に、状態ディレクトリの使用量を表示する。WP5 の purge でイベントとログも消す。
- 保存の fsync を `live` のロックの外に出す。

**受け入れ条件**
- 待機中の CPU が、同じ計測方法で 0.5% 未満になる。
- 前方ページは、空の場合 O(1)、そうでない場合はログ長に比例しない。
- 追記の失敗がクライアントに見える。

---

## WP8: 再起動とアップグレード（P2）

**問題（実測）**
- `daemon stop` は 1,069 ms で終わる。待機中の権限は cancelled として記録される（勝手に承認されることはない）。実行中のターンは途中で止まり、全エージェントが stopped になる。
- 再開は 1 体ずつ手で行う。
- プロファイルを変えるだけでも再起動が必要（README:325）。
- README の systemd ユニット例には、KillMode、TimeoutStopSec、LimitNOFILE、linger の記載がない。
- 稼働中のエージェント 1 体あたり fd を 6 本使う。soft 上限が 1024 の環境では、約 150 体で EMFILE になる見込み（未検証）。

**設計**
- `dgc resume --all [--workspace WS]`。停止前の状態を記録しておき、それを元に再開する。stopped のエージェントへの send には案内を出す。
- `daemon stop --drain`。新しいターンを受け付けずに実行中のターンを待ち、上限時間を過ぎたら通常の停止に移る。
- `dgc daemon reload`。プロファイルだけを読み直す。稼働中のエージェントには影響しない。
- デーモン起動時に `RLIMIT_NOFILE` の soft 上限を hard 上限まで引き上げる。
- README に追記すること:
  - ユニットの `KillMode=mixed`、`TimeoutStopSec=30`（`SHUTDOWN_BOUND` は 18.5 秒）、`LimitNOFILE`
  - `loginctl enable-linger`
  - アップグレードの手順と、バックアップの注意点

**受け入れ条件**
- 再起動の後、`resume --all` で、再起動前に動いていたエージェントだけが再開する。
- drain 停止は、権限待ちを承認しないまま、上限時間内に終わる。

---

## WP9: マージ済みブランチのアーカイブ（P3 の先頭）

**問題**
- 安全確認は、作成時の base コミットより先にあるコミットを数える（`workspace.rs:813-828`）。統合先へマージされたかは見ない。
- そのため、`--ff-only` でマージした後でも「1 commit not in base」で拒否される。
- `--force` は未コミット変更の検査も飛ばすので、作業を失う操作が毎回の手順になる。

**設計**
- 統合先から到達できるコミットは許可する。統合先は `--into REF` で指定し、既定は作成時の base ブランチ名の現在値。
- base ブランチ名を記録していない既存のワークスペースは、従来どおりの判定にする。
- `--force` の意味は変えない。

**受け入れ条件**
- ff マージ、マージコミット、リベース済み（squash なし）のブランチは、`--force` なしでアーカイブできる。
- 未コミット変更、未追跡ファイル、どこにも入っていないコミットがあれば、従来どおり拒否する。
- ブランチを削除する条件（記録したブランチを今もチェックアウトしている）は変えない。
- 統合先がリベースや force push で書き換わった後に、古い情報で許可しない。

**影響範囲:** `workspace.rs`、`model.rs`（base ブランチ名の記録）、`commands/workspace.rs`、README。

---

## WP10: 結果確認（P3）

- **CLI:**
  - `dgc diff ID|WS [--stat] [--base REF]`。エージェント ID を指定した場合は、そのワークスペースの差分を出す。
  - `dgc workspace path WS`。
  - `show` にパスとブランチを表示する。
- **TUI:** 読み取り専用の diff ペインを加える（例: `D`）。権限ダイアログに Edit の差分を出すのは、TUI permission safety の変更なので別に決める。
- git は、既存の時間制限付きヘルパーで実行する。出力は端末向けにエスケープし、巨大な差分は上限で打ち切る。

## WP11: 指定と起動の簡便化（P3）

- **ID の指定:** 一意な前方一致と後方一致を受け付ける（`dgc-protocol/src/ids.rs:31-43`）。曖昧なときは候補を表示してエラーにする。`--project` に名前も受け付ける。cwd からワークスペースを推定する。
- **一覧の絞り込み:** `dgc ls --state/--workspace/--project/--label`。WP5 のフィルタを使う。
- **一括の起動:** `dgc run --new-worktree BRANCH [--base REF]` で、worktree の作成と起動を 1 コマンドで行う。途中で失敗したときに、作った worktree を残すか消すかを決めておく。
- **ラベル:** `run --label k=v`。プロトコルには `labels` があるが、CLI と MCP は常に空にしている（`commands/agent.rs:147`）。

## WP12: 待機と入力（P3）

- **CLI の待機:** `dgc wait ID... [--any|--all] [--timeout]` と `send --follow`。権限待ちになったら戻る挙動は保つ。
- **MCP の待機:** `wait_agents {agent_ids, mode: any|all}`。
  - 対象は呼び出し元の子孫だけで、親には承認させない。
  - 現在の `wait_agent` は 1 体ずつで、最長 300 秒（`mcp/tools.rs:29`）。
- **入力:**
  - `run` と `send` に `--file PATH|-` を加える。
  - TUI では `Ctrl-E` で `$EDITOR` を開く。
  - 貼り付けを 1 行にする TUI の規則は変えず、エディタ経由のときだけ複数行を許す（PROGRESS で決める）。

## WP13: worktree の作成元（P3）

- `workspace create --checkout BRANCH`: 既存のブランチから作る。worktree は dgc 所有として作るが、アーカイブ時にブランチは削除しない。
- `--pr N`: `gh` は呼ばず、`refs/pull/N/head` を fetch する。リモート名は明示する。
- 現在は常に `worktree add -b` で新しいブランチを作る（`workspace.rs:531-536`）。

## WP14: 使用量の表示（P3）

- 現状:
  - `TurnCompleted { usage }` は保存しているが、表示は `turn completed` だけ（`output.rs:470`）。
  - Claude の `total_cost_usd` と `contextWindow` は捨てている（`claude.rs:1328-1330`）。
- `show` と `ls --usage` に累計トークンを、TUI のヘッダーに直近の値を表示する。
- コストは Claude が報告した値だけを表示し、dgc では計算しない。

## WP15: MCP の拡張（P4、要決定）

- `create_agent` に `isolation: "worktree"` と `branch` を加える。親のプロジェクト内に dgc 所有の worktree を作る。削除はユーザー側からしかできないようにする。
- `profile` 引数と `list_profiles` ツールを加える。
  - 「親が自動承認でなければ、子も自動承認にできない」という検査を、プロファイルの解決後に行う。
  - 現在、`mcp/tools.rs:295` は `profile: None` で固定。
- これは監督下の RPC の範囲を広げる変更になる。2026-12-02 のユーザー決定（MCP 相当＋読み取り）との関係を PROGRESS で決める。

---

## 保留とフェーズ B

- **フェーズ A の保留:** Codex の `rpc_failed` が `events.jsonl` とクライアントに残すエラー文と、idle 送信時の `user (queue)` 表示（実機でも観測済み）。WP4 と一緒に扱える。
- **実機での確認待ち:** 猶予を過ぎて届く旧 `init`、Codex の他の種類の承認、必須 MCP の起動失敗。
- **規模の低優先項目:**
  - 全エージェントが共有する broadcast（容量 1024）の lagged
  - rename の後に親ディレクトリを fsync していないこと
  - 未知の版のストアファイルを黙って除外すること
- **フェーズ B:** improvements.md の最小案の順で進める（SSH+tmux の手順化 → 通知とズーム → `--socket`/`DGC_SOCKET`）。WP6 が前提になる。方式はユーザーが決める。

## 採らないもの

- 画像やファイルの添付
- セッション途中のモデルやモードの変更
- コンテキスト圧縮の操作
- 複数ホストへの接続
- ネットワークでの待ち受け

これらは、設計 §2 の非目標に当たるか、プロトコルの大きな拡張を必要とする。必要になった時点で設計を更新する。

## Review Focus

- **WP1:** ユーザー自身の設定と、dgc が加える `useAutoModeDuringPlan:false` が衝突しても、中継される側（false）が勝つこと。
- **WP2:** 目印の環境変数を消した監督下のプロセスが自動起動しても、cgroup の収容で旧世代が止まること。
- **WP3:** 回答欄に入力中のキーが承認に化けないこと（arming と `seen_end` を回答欄にも適用する）。
- **WP5:** purge と同時に走る create、schedule の tick、resume が、削除中のレコードを作り直さないこと。
- **WP6:** 通知コマンドが遅い、失敗する、大量に呼ばれる場合でも、デーモンと権限中継が止まらないこと。
