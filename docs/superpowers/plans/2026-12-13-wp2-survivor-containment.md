# WP2: 異常終了後の生存プロセスの収容 実装計画

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** デーモンが異常終了した後に生き残った監督下のプロセスが、ユーザー権限の接続を得たり、同じセッションを二重に動かしたりできないようにする。

**Architecture:**
- 監督下の子には目印の環境変数を渡し、その環境からの自動起動を拒否する。
- 自動起動するデーモンは `/` に移り、リポジトリ固有の環境変数を引き継がない。
- 子の世代を 0600 の状態ファイルに記録し、新しいデーモンは接続を受け付ける前に前世代を止める。
- Linux では、cgroup v2 の子 cgroup を作れる場合は監督下の子をそこへ入れる。起動時に前世代を `cgroup.kill` で止め、その cgroup からの接続は監督下として扱う。作れない場合と macOS では、記録したプロセスグループで止め、警告を出す。

**Tech Stack:** Rust 1.99.0（MSRV 1.94）、tokio、libc。依存は追加しない。

**Spec:** [ロードマップ WP2](2026-12-12-orchestrator-gap-roadmap.md#wp2-異常終了後の生存プロセスp0improvements-高-3)、[設計](../specs/2026-11-25-orchestrator-design.md)、AGENTS.md「Security invariants」

## 決めたこと

ユーザーは 2026-12-13 に「cgroup＋記録で段階的」を選んだ。

### 自動起動の制限
- daemon が起動する子にはすべて `DGC_SUPERVISED=1` を渡す。`spawn_registry` を通るプロバイダ、スクリプト、プローブが対象。
- `DGC_SUPERVISED` が空でない環境では、次の 3 つがデーモンを起動しない。
  - `Client::connect_or_spawn`
  - `dgc daemon start`
  - `dgc daemon run`

  エラー文は `dgc daemon is not running; supervised processes cannot start it`。目印は消せるので、これは多層防御の一つにとどまる。
- `spawn_daemon` の扱い:
  - 作業ディレクトリは `/` にする。
  - 次の環境変数は引き継がない。

    | 種類 | 変数 |
    |---|---|
    | Git のリポジトリ文脈 | `GIT_DIR`、`GIT_WORK_TREE`、`GIT_INDEX_FILE`、`GIT_PREFIX`、`GIT_COMMON_DIR`、`GIT_OBJECT_DIRECTORY`、`GIT_ALTERNATE_OBJECT_DIRECTORIES`、`GIT_NAMESPACE` |
    | 入れ子の Claude の目印 | `CLAUDECODE`、`CLAUDE_CODE_ENTRYPOINT` |
    | dgc が子に渡す変数 | `DGC_SUPERVISED`、`DGC_WORKSPACE_ID`、`DGC_WORKSPACE_PATH`、`DGC_SCRIPT_NAME` |

  - 資格情報や設定の変数（`CODEX_HOME`、`ANTHROPIC_*` など）には触れない。

### 世代の記録（全プラットフォーム）
- **保存先と書式:** `<state>/run/generation.jsonl`（0600、シンボリックリンクを辿らない）に JSON Lines で書く。
- **ヘッダ:** 1 行目に世代の情報を書く。
  - `generation`: 128 bit の乱数を 16 進にしたもの
  - デーモンの `pid` と `started`（プロセス開始時刻。既存の `ProcessInfo.started` と同じ単位）
  - `cgroup`: 使う場合はその絶対パス、使わない場合は `null`
  - `clean`: `false`
- **追記する行:**
  - 子を登録したとき: `{"add":{"pid","started","pgid","agent_id"|null}}`
  - 登録を外したとき: `{"remove":{"pid","started"}}`
  - 正常停止の最後: `{"clean":true}`
- **fsync しない:** 守る対象はプロセスの異常終了で、ページキャッシュは残る。電源断のときは生存プロセスも残らない。
- **起動時の処理:** 新しいデーモンは `InstanceLock` を取った後、ソケットを bind する前に前世代のファイルを読む。
  - `clean` で終わっていなければ、前世代を止める（次節）。
  - 止め終えたら新しい世代のファイルで置き換える。
- **壊れたファイル:** 読めない行は飛ばし、警告に件数だけを出す。読めた行の処理は続ける。

### 前世代を止める（起動時、接続受付の前）
1. **cgroup:** ヘッダの `cgroup` が次の条件をすべて満たすときに使う。
   - `/sys/fs/cgroup/` の下にある
   - `..` を含まない
   - 最後の名前が `dgc-` で始まる
   - 所有者が自分の uid

   条件を満たせば `cgroup.kill` に `1` を書き、`cgroup.events` の `populated 0` を最大 5 秒待ってから `rmdir` する。
2. **プロセスグループ:** 記録が残っている各 `pgid` について、グループの先頭プロセスを確かめる。
   - 先頭（pid == pgid）が生きていて開始時刻が一致するときは、`killpg` してよい。
   - 先頭が死んでいても、その pgid を持つプロセスが残っているときは、`killpg` してよい。pgid が使われているあいだは pid が再利用されないためである。
   - それ以外は再利用とみなして触らない。

   まず SIGTERM を送り、最大 2 秒待ってから SIGKILL を送る。
3. **止められなかったもの:** 生き残ったプロセスがあれば、`agent_id` ごとに「旧世代のプロバイダが生存中」と覚え、警告を出す（pid と件数だけ）。
4. **時間の上限:** 全体で 8 秒以内に終える。クライアントの `SPAWN_WAIT`（15 s）に収まる。

### Linux の cgroup による収容
- **作る場所:** 起動時に `/proc/self/cgroup` の `0::` 行からデーモン自身の cgroup を読み、その下に `dgc-<generation>` を作る。
- **作れない場合:** 次のどれかに当たれば、記録だけの方式に落とす。
  - cgroup v2 ではない
  - 書き込めない
  - `cgroup.kill` がない（カーネル 5.14 未満）
  - 作成や移動に失敗した
- **子の移動:** `spawn_registry` の子は exec の前（`pre_exec`）に、その cgroup の `cgroup.procs` に `0` を書いて入る。fd は fork の前に開き、`write` は async-signal-safe である。
  - 移動に失敗したら、その子の起動は失敗させない。そのデーモンは記録だけの方式に切り替え、警告を 1 回出す。
- **正常停止:** 子がすべて終わった後に `rmdir` する。
- **接続の分類:** ピアの `/proc/<pid>/cgroup` が次の cgroup かその子孫のときは、監督下として扱う。
  - 現在の世代の cgroup
  - 止めきれなかった前世代の cgroup

  既存の祖先判定で登録済みのエージェントと分かれば、従来どおりその文脈にする。分からなければ `Restricted` にする。
- **状態の表示:** `dgc daemon status` に収容方式を出す。
  - `DaemonStatus` に `containment: {"mode":"cgroup"|"process_groups","reason":<種別>|null}` を追加する。
  - 人間向けの出力: `containment: cgroup` または `containment: process groups (REASON)`。
  - `process_groups` のときは起動時に `daemon.log` へ警告を出す。
- **macOS:** 常に `process_groups`（reason `unsupported`）。

### resume の二重起動を防ぐ
- 前世代のプロバイダが生存中と記録されたエージェントは、プロバイダを起動する操作（resume、または停止中のエージェントへの send）を拒否する。
  - エラーコードは既存の `CONFLICT` 系、なければ `INVALID_STATE`。
  - エラー文は `a provider process from the previous daemon is still running (pid N)`。
- 操作のたびに生存を確かめ直し、終了していれば通常どおり起動する。

### プロトコル
- `DaemonStatus` への追加は応答の項目を増やすだけである。`PROTOCOL_VERSION` を上げるかどうかは、`dgc-protocol/src/lib.rs` と README の既存の規則に従う。規則がなければ上げない。

## Global Constraints
- AGENTS.md の Security invariants を弱めない。すべての子は `spawn_registry` を通す。
- `tracing` には pid、件数、種別、ID だけを出す。cgroup のパスはユーザー名を含みうるので、ログには出さない。
- 状態ファイルは 0600 で、シンボリックリンクを辿らない。
- テストでは実際の `claude` や `codex` を使わない。`tempdir()` と `DGC_STATE_ROOT` を使い、起動したデーモン、偽プロバイダ、cgroup を残さない。
- 依存は追加しない。固定ツールチェーン 1.99.0 を使い、MSRV 1.94 を守る。

## Review Focus
1. **pid の再利用:** 記録した pid やグループが別のプロセスに再利用されていたら、何もしない。
2. **cgroup が使えない CI:** GitHub Actions の Linux ランナーなどでは、記録の方式で同じ受け入れ条件を満たし、警告を出す。cgroup のテストは使えるときだけ走らせ、使えないときは理由を表示して成功にする。
3. **自分の cgroup の外に触らない:** 改ざんされた記録でも、`dgc-` で始まり自分が所有する cgroup 以外には書き込まない。
4. **起動の時間:** 前世代を止める処理が遅くても、自動起動したクライアントは時間切れにならない（8 秒以内）。
5. **正常停止と再起動:** `clean` の記録があれば、次の起動で何も止めない。

---

### Task 1: 自動起動の制限と起動環境の整理

**Files:** `crates/dgc-client/src/lib.rs`、`crates/dgc-cli/src/commands/daemon.rs`、`crates/dgc-daemon/src/process.rs` または `spawn_registry.rs`（子への目印）、`crates/dgc-client` と `crates/dgc-cli/tests` のテスト、README

- [x] **テストを書く:**
  - `supervised_environment_does_not_autostart`: `DGC_SUPERVISED=1` で `dgc ls` を実行すると失敗し、デーモンが起動しない（ソケットも lock の pid も作られない）。エラー文を確かめる。
  - `daemon_start_refuses_supervised_environment`: `daemon start` と `daemon run` も拒否する。
  - `spawned_daemon_runs_from_root_without_repo_env`（Linux）: `GIT_DIR`、`CLAUDECODE`、`DGC_WORKSPACE_ID` を設定して自動起動する。デーモンの `/proc/<pid>/cwd` が `/` で、`/proc/<pid>/environ` にそれらがなく、`PATH` は残っていることを確かめる。
  - `supervised_children_receive_marker`: 偽プロバイダとスクリプトの環境に `DGC_SUPERVISED=1` がある。
- [x] 失敗することを確かめ、実装し、成功させる。
- [x] README の on-demand daemon の環境変数の説明を更新する。
- [x] Commit: `fix: refuse daemon autostart from supervised processes`

### Task 2: 世代の記録、起動時の停止、resume の拒否

**Files:** `crates/dgc-daemon/src/spawn_registry.rs`（登録と解除の記録）、新規 `crates/dgc-daemon/src/generation.rs`、`server.rs`（起動順序）、`lib.rs`、`agent.rs`（resume と send の拒否）、`dgc-protocol/src/methods.rs`（`DaemonStatus`）、`commands/daemon.rs`、テスト

- [x] **テストを書く:**
  - `startup_stops_previous_generation_process_groups`: 専用プロセスのデーモン（`dgc daemon run`）で、長く動くスクリプト（`sleep`）と、ターン中で止まる偽プロバイダを起動する。デーモンを SIGKILL し、新しいデーモンを起動したら、両方が止まっている。
  - `startup_ignores_reused_pids`: 記録の pid を、開始時刻が違う無関係のプロセス（テストが起動した `sleep`）に向ける。新しいデーモンはそれに触らない。
  - `clean_shutdown_leaves_nothing_to_stop`: 正常停止の後の起動では、何も止めない。
  - `resume_refuses_while_previous_provider_survives`: 止められなかったプロバイダを模す（テスト用の注入）。resume がエラーになり、そのプロセスが終われば resume できる。
  - `generation_file_is_private_and_never_follows_symlinks`
  - `daemon_status_reports_containment`
- [x] 失敗することを確かめ、実装し、成功させる。
- [x] Commit: `fix(daemon): stop the previous generation's processes at startup`

### Task 3: Linux の cgroup による収容と接続の分類

**Files:** `crates/dgc-daemon/src/spawn_registry/linux.rs` または新規 `cgroup.rs`、`process.rs`（`pre_exec` での移動）、`peer/linux.rs`（分類）、`generation.rs`、テスト

- [x] **テストを書く**（cgroup を作れない環境では理由を表示して成功にする）:
  - `cgroup_contains_setsid_escapes`: スクリプトが `setsid sleep` で抜けたプロセスを作る。デーモンを SIGKILL して再起動すると、それも止まっている。
  - `cgroup_peer_is_supervised`: 前世代の cgroup に残したプロセスからの接続を `Restricted` に分類する。cgroup のパスの判定は単体テストでも確かめる。
  - `cgroup_path_validation_rejects_foreign_paths`: `/sys/fs/cgroup` の外、`..`、`dgc-` 以外の名前、他人の所有を拒否する。
  - `cgroup_is_removed_on_clean_shutdown`
  - `falls_back_to_process_groups_when_cgroup_unavailable`: 書けない cgroup を注入し、`containment` が `process_groups` になって警告が出る。
- [x] 失敗することを確かめ、実装し、成功させる。
- [x] Commit: `fix(daemon): contain supervised processes in a cgroup on Linux`

### Task 4: 文書と実地確認

- [x] README の「Security properties and limits」に次を書く。
  - 自動起動の制限
  - 前世代の停止
  - cgroup と記録の違い
  - 記録だけの方式では setsid で抜けたプロセスが残りうること
  - `daemon status` の表示
- [x] AGENTS.md の Security invariants（`spawn_registry` の行）に、起動時の前世代の停止と自動起動の制限を加える。`check-agent-guidance.py` を通す。
- [x] `docs/ai/architecture.md` に、起動順序と分類の変更を書く。
- [x] 実地確認（実際のプロバイダは使わない）: 一時的な状態ルートとリポジトリを使い、元の実測を再現する。
  - `dgc.json` に、0.5 秒ごとに `dgc script ls` を呼んで結果をファイルに書くスクリプトを置く。
  - デーモンを SIGKILL した後、ループの呼び出しが自動起動しないことを確かめる。
  - 端末から `dgc ls` を実行すると、新しいデーモンがループを止めることを確かめる。
  - FORBIDDEN から成功への遷移が起きないことを確かめる。
  - 確認の後、プロセスと cgroup が残っていないことを確かめる。
- [x] PROGRESS の「現在の作業」「決定事項」（2026-12-13 のユーザーの選択）「検証記録」、improvements.md の高 3、ロードマップの WP2 の状態を更新する。
- [x] Commit: `docs: document survivor containment`
