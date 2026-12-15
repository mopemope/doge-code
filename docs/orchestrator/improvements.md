# 改善候補（2026-12-02 の監査）

実プロバイダ受け入れ（2026-12-02）と並行して、読み取りのみの監査を 3 本（デーモンの信頼性、CLI/TUI の使い勝手、セキュリティ・運用・保守性）行った結果。[PROGRESS](PROGRESS.md) の保留台帳に無いものだけを載せる。行番号は develop `a710dac` 時点で、着手時にコードで再確認する。確度は監査時点の評価で、「要実機確認」は未検証。

2026-12-12 の再調査で各項目を再検証し、新しい不足と合わせて[実装計画](../superpowers/plans/2026-12-12-orchestrator-gap-roadmap.md)の作業パッケージに割り当てた。着手順はその計画に従う。

## 高
1. **対応済み（WP5）。** タイトルとラベルに上限を設け、CLI・TUI・MCP の一覧をページングした。アーカイブ済みの記録と状態ファイルはユーザー専用の `dgc purge` または任意の保持期間で削除できる。新規エージェント用スケジュールは `--archive-when-done` で成功した実行だけを自動アーカイブできる。未指定の実行と失敗は記録が残る。[WP5 の計画](../superpowers/plans/2026-12-12-wp5-agent-purge-list-paging.md)
2. **対応済み。** Codex の `workspace-write` から AF_UNIX でデーモンに接続できることを確認した。監督下の接続はサーバーで読み取りと許可された子孫操作に制限し、Linux では孤児も subreaper で引き取る。観測・判断・検証は [PROGRESS](PROGRESS.md#監督プロセスからのソケット認可) を参照。
3. <a id="daemon-abnormal-exit"></a> **対応済み（WP2）。** 監督下の子からの自動起動を拒否し、後継デーモンは接続受付前に前世代を止める。Linux では利用可能なら世代別 cgroup を使い、それ以外では開始時刻を照合したプロセスグループを使う。確認済みの旧プロバイダが生きている間は再開を拒否する。記録だけの方式では別グループに移った子や同一性を確認できないグループが残りうる。[WP2 の計画](../superpowers/plans/2026-12-13-wp2-survivor-containment.md) [適用範囲](../../README.md#security-properties-and-limits)
4. 権限待ち・完了の通知なし（`render.rs:427-450` は件数表示のみ）。方針: TUI のベル/OSC 9/777、明示設定時のみの `notify_command`（ID と種別だけ渡す）。
5. 前方ページ読み出しが毎回ログ全体を JSON 解析し、std Mutex を保持（`events_log.rs:143-150,312-335`、`agent.rs:1223-1232`、`handlers.rs:268-281` は spawn_blocking なし）。`dgc logs` は O(n²)。方針: `since_seq >= last_seq` で即空、rotated の最終 seq で読み飛ばし、seq だけの軽量解析、spawn_blocking。

## 中
- ソケット認可の残存リスクは、監督外のプロセスを経由した接続、macOS での孤児の離脱、古い Linux の PID 再利用競合、他の Unix での UID のみの照合、異常終了後の生存プロセス。MCP 有効のエージェントが、親より緩い非自動承認モードの子（例として Codex の `untrusted` から `workspace-write`）を作成できる挙動も従来からある。[異常終了の対策（高 3）](#daemon-abnormal-exit) [README の適用範囲](../../README.md#security-properties-and-limits)
- ID の完全一致のみ（`ids.rs`）。末尾/一意部分一致、cwd からのワークスペース推定、project 名指定。
- `resume --all`、stopped への send に案内（`agent.rs:1067-1083`）。
- `workspace diff` と TUI の diff ビュー。archive の安全確認で「HEAD/統合先から到達可能」を許可（マージ済みでも `--force` が要る問題）。既存ブランチ/PR からの worktree 作成。
- 複数行プロンプト（CLI `-`/`--file`、TUI `$EDITOR`）。`send --follow`、`dgc wait`。
- **対応済み（WP2）。** 自動起動デーモンの cwd は `/`。Git のリポジトリ文脈、Claude の入れ子目印、dgc の監督下の目印を継承対象から外した。
- ソケット（XDG_RUNTIME_DIR）とロック（state dir）の食い違いで 15 秒後に原因不明の SpawnTimeout（`lib.rs:157-185`）。ロックに pid とソケットパスを記録して表示。
- `git worktree add` 30 秒タイムアウト後にブランチ・ディレクトリ・`.git/worktrees` が残る（`workspace.rs:31,257-287,525-538`）。archive の削除タイムアウト後は非 force で拒否される（`workspace.rs:846-870`）。
- `live` std Mutex を保持したまま fsync を伴う保存（`agent.rs:534-538,866-888,1033-1046,1151-1160`）。
- イベント追記失敗時に broadcast もされず利用者に見えない（`agent.rs:426-436`）。起動時の復旧に失敗したエージェントが running のまま固まる（`server.rs:351-353`）。
- 使用量（トークン）を保存しているが表示しない（`output.rs:470`）。
- TUI: `?` ヘルプ、`/` 絞り込み、workspace archive・script 操作、狭い画面のズーム。権限ダイアログの読み取り専用詳細ペイン（Edit の diff。PROGRESS での明示決定が必要）。
- 既存保留で優先度を上げるもの: `Client::call` 全体タイムアウトなし（M1 Task 6、`dgc mcp` に影響）、git タイムアウトが子孫を kill しない（Task 7）、lag 後のアイドル購読（Task 13）、biased select（Task 8）、systemd の cgroup 停止の注記（Task 14）。

## 低
- WP3 の TUI（2026-12-15 の最終レビュー）: `finish_failed_permission_reply` の要求 ID の照合（`tui/update.rs`）を外しても全テストが通る。外すと、前の要求への遅れた失敗が、送信中の別のダイアログの `sending` を戻す（同じ要求への二重送信になりうるが、誤承認にはならない）。また、再接続で応答の返事だけが失われると、自分の応答が適用されていても `This request was resolved elsewhere` と表示される。
- WP3 の再レビュー m4。`permission.list` には応答のバイト予算がない。`Write` など `raw` が 64 KiB 近い要求が約 16 件保留になると、応答が 1 MiB のメッセージ上限を超え、TUI のスナップショットと `permit ls` / `permit show` が失敗する。`agent.rs` の `pending_permissions` にバイト予算を設ける。
- WP2 の配線を守るテストが足りない（2026-12-14 の最終レビュー）。次の変異は全テストを通過した: TUI の `Backend::start` を自動起動許可に固定する、`stop()` の凍結中 SIGKILL 経路を無視する、`killpg` の判定結果を無視する（常に使う、使わない）、プロセスの再走査を外す、凍結できない混在グループにも個別シグナルを送る。いずれも現行の実装は正しいことを実機で確認済み。
- 凍結できない混在 cgroup の警告は、資格情報の異なるプロセス数だけを数え、停止しなかった同 UID のプロセスを数えない。
- Purge はスナップショット取得が 4 回競合すると、フォールバックで全件を `live` ロック内で読み取る。
- 停止で中断された purge は `daemon_shutting_down` を返し、削除済み ID の一覧を返せない。RPC の purge ワーカーは停止時に明示的に join していない。
- フィルタ付きの `agent.list` は、該当件数が少ないと残りの全記録を非同期ワーカー上で同期的に走査する。従来からある制約。
- テストのプロバイダ探索を隔離する。`crates/dgc-cli/tests/agent_cli.rs` に 17 か所ある `with_workspace(None)` では、デーモンが親の `PATH` を継承する。Codex の設定がないテストでも、デーモンが実 `codex --version` を照会する場合がある。
- プロトコル版の完全一致でアップグレードのたびに全エージェント停止（`server.rs:596`）、`mcp_program` が旧 exe を指す（`agent.rs:667`）、README に systemd のアップグレード手順なし。
- `daemon.log` のローテーションなし・権限締め直しなし（`lib.rs:287-302`）。
- `StoreError::Json` の serde 文言（値を含みうる）が tracing に出る（`store.rs:37-41`、`workspace.rs:95-96`）、`load_queue` も同様（`agent.rs:207`）。
- `config.toml` の所有者・権限未検査（`config.rs:99-116`）。`queue.json` 読み込みに O_NONBLOCK/通常ファイル判定なし（`agent.rs:197-201`）。
- ストア形式の移行手段なし（`STORE_VERSION=1`）。`write_atomic` の `.tmp-*` が残る。queue に上限なし。ローテーションで欠けた範囲を黙って飛ばす。
- 保守: 巨大ファイル（codex.rs 1591、claude.rs 1326、agent.rs 1301、tui/state.rs 1228、tui/update.rs 1212 行＋テスト）、アダプタの重複（startup_failure、settle_stderr、定数）、`startup_failure` が stderr 末尾を error に入れる契約のずれ、sleep ベースのテスト、CI（audit/deny、timeout-minutes、actions の SHA 固定、permissions）、PROGRESS.md 1763 行の分割。
- シェル補完、schedule update、`dgc doctor`、`dgc open ID`（provider の resume コマンドを表示するだけ）。

## フェーズ B 最小案
SSH+tmux で `dgc tui` を正式手順化（実装不要）→ 通知フックと狭い画面のズーム → `ssh -L` のソケット転送向けに `--socket`/`DGC_SOCKET`（自動起動しない）。
