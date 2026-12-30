# オーケストレーター移行 進捗

このファイルが進捗の唯一の正本。Claude Code / Codex どちらで作業する場合も、
最初にここを読み「現在の作業」から再開する。

- 設計書: [2026-11-25-orchestrator-design.md](../superpowers/specs/2026-11-25-orchestrator-design.md)
- 計画: [M0](../superpowers/plans/2026-11-25-orchestrator-m0-scaffold.md) / [M1](../superpowers/plans/2026-11-25-orchestrator-m1-daemon.md) / [M2](../superpowers/plans/2026-11-26-orchestrator-m2-tui.md) / [M3](../superpowers/plans/2026-11-26-orchestrator-m3-cutover.md) / [M4](../superpowers/plans/2026-11-26-orchestrator-m4-profiles-handoff.md)
  / [M5](../superpowers/plans/2026-11-27-orchestrator-m5-schedules-scripts.md)
  / [M6](../superpowers/plans/2026-11-27-orchestrator-m6-mcp-subagents.md)
  / [不足機能の実装計画（2026-12-12）](../superpowers/plans/2026-12-12-orchestrator-gap-roadmap.md)
  / [WP5](../superpowers/plans/2026-12-12-wp5-agent-purge-list-paging.md)
  / [WP2](../superpowers/plans/2026-12-13-wp2-survivor-containment.md)
  / [WP3](../superpowers/plans/2026-12-15-wp3-question-plan-relay.md)
  （M2 以降の計画は、前のマイルストーン完了時に作成する）

## 運用ルール

- タスクを 1 つ終えるごとに、コードとこのファイルを同じコミットに含める。
- 中断するとき（トークン切れが近いときを含む）は「現在の作業」を更新してコミットする。
  未完成のコードは `wip(scope): ...` コミットにしてよい。
- エージェント固有の記憶、TODO ツール、セッション状態に頼らない。必要なことはここに書く。
- 状態: `未着手` / `作業中` / `完了` / `保留`

## 現在の作業

- daemon の GitHub 公開機能は [#248](https://github.com/mopemope/doge-code/pull/248) で develop にマージ済み（59bc824）。以下は実装と実証の記録。
  - 実装 PR の最終版 b607062 で Linux、Rust 1.99.0 の fmt、Clippy、ロック済みテスト 1400 件成功（3 件 ignored）、guidance 40 件成功。公開処理 21 件を含む。[PR の CI](https://github.com/mopemope/doge-code/actions/runs/52770319592) は必須6件成功、macOS は既存設定でスキップ。マージ後のツリーと検証対象が一致した。
  - 実際の Claude Code と Codex を使い、CI の失敗注入には隔離した bare リモートと模擬 API を使用した。実装タスクでは双方のやり取りで修正上限に到達し、daemon が公開前に停止した。残りの修正と独立レビューを経て #248 の提出とマージは手動で行った。
  - 実際の GitHub への自動公開の確認には、この検証記録だけを更新する別のワークフローを使う。起点は develop の 59bc824。設定は cycle_check = "guidance"、CI は必須6件、公開先は mopemope/doge-code、マージ先は develop。確認時は workflow show の delivery にある PR 番号・head・merge と GitHub の記録を照合する。

- 2026-12-30 daemon の GitHub 公開（codex/daemon-github-delivery → develop）。ローカル CLI で cycle_check、--background、--publish、--pr-title、--ci-workflow、--require-job、--merge を明示。TUI 終了後も統合結果の push、PR 作成、CI 監視、失敗時の修正と再検証、マージ確認を続ける。[端末記録](github-delivery-screen.txt)。
  - Linux、Rust 1.99.0、Git 2.98.0、gh 2.108.0。develop dae538b の隔離クローン、専用 DGC_STATE_ROOT、ローカル bare リモートと模擬 GitHub API を使用。実際の Claude Code 2.1.358 が Rust を変更し、codex-cli 0.180.0 が承認。模擬 CI 失敗後に Claude Code が専用スクリプトで失敗を再現し、修正してコミット。Codex の再承認、再テスト、同じブランチへの再 push、成功2回、模擬マージと bare の SHA 一致を確認。権限3件を個別確認し許可。TUI 再表示後に検証 daemon と tmux を停止。
  - 独立レビューと再確認（計約11.6万トークン）で CI の PR 紐付け、再開、送信先 URL の固定と書き換え拒否、失敗に伴う後続スキップ、照会中の停止操作を修正。GitHub API の実際のフィールドは #247 で確認。
  - 追加レビューの5件を修正。push は観測済みのリモート SHA（新規時は不在）を条件にし、マージ直前に PR・base・CI を再照会。mergeCommit のない MERGED は照会エラーとして3回で停止し、その他の公開エラーは自動進行を解除。必須ジョブの失敗はレビュー待ちより先に修正を開始。停止の保存と同時に driver を解除し、直後の同じ要求で再開可能。回帰試験を追加（単体4件、実プロセス試験の拡張）。実際の Claude Code が修正し、単体7件と Clippy が成功。最終照会中も停止できるようロックを解放し、復帰時に保存記録と起動状態を照合。例外時の driver 解除も保存して再起動での意図しない続行を防ぐ。公開状態の保存失敗時はロック内で稼働一覧から外し、解除した記録の保存を再度試みる。
  - 実公開用の隔離クローンでは Codex が上記5件を指摘し、Claude Code が 723678f で修正。停止処理の追加修正後、独立レビューで重大な指摘なし。公開対象を検証したツリーに限定するため検証用の pre-push hook を使用。
  - 2回目のレビューの6件を修正。最終照会後に承認と指摘を再評価し、マージ意図の保存まで admission を保持。最終照会で観測した宛先変更は待機に戻さず停止。修正上限での停止後も同じ要求で再照会可能（追加修正なし）。Git と gh の時間切れではプロセスグループを終了。CI ファイルは途中のコミットも `--full-history` で検査。公開中の進捗画面から g の案内を削除。マージ API は base を照合しないため、最終照会後の再評価中に base が変わる余地は残る。回帰試験を追加（単体4件、実プロセス試験の拡張）。193341a の独立再レビューで重大な指摘なし。ホスト側でビルド、workflow::ship 10件、workflow_progress_points 2件、tui-deps 成功。完了済みの検証環境で TUI を開き直し、g の案内が消えた端末記録を更新。
  - 修正回数上限で公開前に停止したため、さらに4件を手動修正。push・PR 作成でも承認の照合から意図の保存まで排他し、外部通信中は共通ロックを解放。PR 番号記録前にマージされた場合も復旧。Actions の実行一覧を照合し、同一 SHA の後続実行の待機中に古い成功でマージしない。再レビューで Actions の障害が宛先変更を隠し得る点を修正し、照合後に限り実行一覧を取得する。変更後の再レビューで指摘解消、workflow::ship 12件と Clippy が成功。
  - 193341a 修正後の rust 成功（fmt、Clippy、1385件成功、3件 ignored）。模擬 CI で再起動後も同じ PR を監視し、マージ直前だけの宛先変更と照会中のローカル指摘追加で停止、解消後に完了を確認。guidance 40件成功。macOS 未実施。
  - 新規の ship.release での初回レビューの5件を修正。必須ジョブを最新の試行（run_attempt）のジョブ一覧と照合。同じブランチと SHA の全ワークフロー（push を含む）の完了を待つ。マージ直前の照会失敗も連続エラーに加算。監視120回の上限を最初の成功観測にも適用。daemon はワークフローごとに1つのタスクで進め、GitHub の応答待ちが他を止めない。回帰試験を追加（単体6件、模擬 API に試行別ジョブを追加）。c007f3a で rust 1393件、guidance 40件成功。実 GitHub API で #247 の必須6件と macOS のスキップを取得。
  - ship.release の再レビューの5件を修正。push と事前確認の Git を統合 worktree で実行し、pre-push が元の checkout を参照しない。必須ジョブの失敗は、他のチェックが失敗していても全件完了後に修正を開始。読み取り失敗も監視120回に加算。panic したワークフローは driver を解除して保存し、同じ要求で再開可能。--pr-body-file は CLI でも8192バイトまでに制限。回帰試験を追加（単体5件、実プロセス試験で push の実行場所を確認）。Claude Code が 135f78d で修正。独立レビューで重大な指摘なし。ホストでビルド、公開処理19件、ワークフローの進行・異常時の解除3件、PR 本文の上限1件、fmt、Clippy、rust 1398件、guidance 40件成功。
  - ship.release の実 Codex が残り3件を指摘して上限で停止。停止・再開をまたぐ古い照会を世代番号で棄却し、最終照会だけの連続失敗とマージ受領情報の欠けた応答にも上限を適用。独立再レビューで重大な指摘なし。公開処理21件、関連4件成功。この時点で自動進行を停止したまま実装 PR の手動提出に移った。

- 2026-12-30 daemon 開発サイクル（codex/daemon-development-cycle → develop）。G の Cycle または TOML の cycle_check と --background で有効化。TUI 終了後もタスクごとに指定テスト、別プロバイダーによるレビュー、元の担当による修正、再検証を実行。承認後に依存先を起動し、全件承認後に別 worktree で統合して同じテストを実行。[端末記録](development-cycle-screen.txt)。
  - Linux、Rust 1.99.0、Git 2.98.0。develop 2354e65 の隔離クローンに検証専用の Rust ファイル2本と rustc --test の cycle スクリプトを追加。専用 DGC_STATE_ROOT と tmux の TUI で Claude Code 2.1.358 と codex-cli 0.180.0 を並列起動し TUI を終了。Claude Code の2回の書き込み要求を内容確認後に個別許可。
  - Claude Code は Codex の切り上げ除算を承認。Codex が Claude Code の上限値の誤り（8のところ9）を指摘し、元の Claude Code が修正と境界値テストをコミット。再検証後 Codex が承認。スクリプトは各初回、修正後、統合後の計4回成功。両 HEAD の取り込みと元ブランチ不変、TUI 再表示で完了2件・修正1回、daemon 再起動後の状態一致と保留権限0を確認。検証 daemon と tmux を停止し一時領域を削除。
  - 独立レビューと再確認（計約7.6万トークン）で起動枠待ち、無効化された上限の復旧、最終統合の競合、未コミットとテスト後の変更の区別、競合画面の案内を修正。子プロセス起動の静的チェックと衝突した状態表示メソッドを改名し再確認。
  - workflow 37件、tui:: 416件、tui-deps、rust（fmt、Clippy、1372件）、guidance 40件成功。macOS 未実施。

- 2026-12-30 daemon によるワークフロー自動進行と再起動復旧（codex/daemon-workflow-driver → develop）。TUI の G で実行を確認するか CLI の workflow run --background を指定。TUI 終了後も並列実行、進捗管理、成功したグループの後続予約を継続する。G で再表示、s または workflow stop-auto で解除。[端末記録](workflows-screen.txt)。
  - Linux、Rust 1.99.0。develop a2233eb の隔離クローンと専用 DGC_STATE_ROOT で Claude Code 2.1.358 と codex-cli 0.180.0 を使用。tmux の TUI から読み取り専用の先行2件と両方に依存する1件を設定し、TUI を終了。1回目は daemon だけで後続を起動。2回目は先行2件が成功し後続が ready の時点で daemon を停止。元 TOML を退避して再起動し、後続のみ起動することを確認。
  - 3回目は別 Run で実行枠を埋め、先行2件とも queued の状態で TUI と daemon を終了。TOML を退避し枠を1から2に変更して再起動。両方の attempt ID を維持し、各ターンは一度だけ開始。別 Run は中断のまま、3ワークフロー計9件が成功。完了後にもう一度再起動し、合計10 Run、保留権限0。検証用 daemon と tmux を停止し、一時ディレクトリを削除。
  - 独立レビューと再確認（概算3.8万トークン）で一時停止中と予約記録中の復旧、起動設定の照合、読み込みエラー後の停止と表示、停止中の待ち時間を修正。daemon_workflow 6件、workflow 28件、parallel_runs 8件、tui:: 412件、tui-deps、rust 1361件、guidance 40件成功。macOS 未実施。

- 2026-12-30 TUI のワークフロー作成と進捗表示（codex/tui-workflow-board → develop）。ツリー G からプロジェクト、基点、保存先、最大32件のタスクと複数の依存先を設定。実行内容を確認後、独立タスクを並列に予約し、先行グループの成功後に後続を起動。進捗画面で件数、状態、担当、依存関係を確認し Enter で競合画面へ移動できる。[端末記録](workflows-screen.txt)。
  - Linux、Rust 1.99.0、Git 2.98.0。develop 051f446 の隔離クローン、専用 DGC_STATE_ROOT、tmux で Claude Code 2.1.358 と codex-cli 0.180.0 を実行。1回目は読み取り専用の2件が66ms差で開始。両方の完了後に後続1件が自動起動し、全件成功。
  - 2回目は Claude が monitor.rs、Codex が workflow_input.rs にテストを追加。Edit 1件は許可画面で内容を確認。未コミットの間は後続が prerequisite_unavailable で待機。両方の差分を確認し隔離先で個別にコミット後、G から元の TOML を再確認して再開。後続の Claude が両テストを確認。両コミットが祖先であることと、統合先で board_parallel_ が4件通ることを確認。検証用の変更は製品に含めない。
  - 入力中に daemon を停止し、再接続後に下書き、依存先とプロファイルを再確認。再起動後も2ワークフロー、6 Run、保留権限0。専用 daemon と tmux を停止し、一時ディレクトリを削除。
  - 独立レビューと再確認（概算5.6万トークン）で切断時の下書き保持、設定再検証、部分的な起動失敗後の再取得、ゲートの案内と警告の解除を修正。tui::workflows 14件、workflow 22件、tui:: 412件、tui-deps、rust 1355件、guidance 40件成功。macOS 未実施。

- 2026-12-30 TUI の競合解決画面（codex/tui-workflow-conflicts → develop）。ツリー W で保存済み workflow を選び、元の競合をファイル・行番号・箇所別に表示。c / x で解決担当を起動、D で差分確認、v で検証、r で後続予約。t は失敗した解決担当を再試行。画面記録は [conflicts-screen.txt](conflicts-screen.txt)。
  - Linux、Rust 1.99.0、Git 2.98.0。doge-code の develop 6db7858 を隔離クローンし専用 DGC_STATE_ROOT と tmux で2回確認。Claude Code 2.1.358 と codex-cli 0.180.0 が monitor.rs の同じ位置に別のテストを追加。個別コミット後に TUI で434〜442行を確認、1回目は Codex、2回目は Claude を TUI から起動。許可は既存の権限画面で Edit ごとに確認。事前に隔離先の dgc.json を確認して信頼し、TUI の v で validate_join が2テストを実行。どちらも通過後に r で後続の Claude が自動起動、両テストの内容を確認して complete。元の2コミットを直接の親に保持、元 worktree は clean。
  - 修正版で画面縮小時の y 無効、解決案変更後の resolution_changed と予約抑止、再読み込み後の検証を確認。再起動後も TUI の解決元 ID は同一、合計8 Run、保留権限0。検証用 daemon と tmux は停止し一時クローンを削除。
  - 独立レビューと再確認（概算4.9万トークン）で拒否理由の保持、古い依存関係の表示、切替中の古いプレビュー除去、検査用接続の分離、確認画面の高さ判定、手動ゲート付き再試行を修正。workflow_resolution 1件、tui_conflict 11件、tui:: 398件、workflow 8件、rust 1341件、tui-deps、guidance 40件成功。macOS 未実施。

- 2026-12-30 workflow の競合可視化と解決後の自動再開（codex/workflow-resolution → develop）。CLI の show / wait / run で競合パスと解決担当の ID を表示し、run --resolve STEP --provider claude|codex で対象の依存ステップを検証後に予約する。解決担当の失敗は workflow retry の対象。予約元は RunOrigin.resolved_by に記録。
  - Linux、Rust 1.99.0、Git 2.98.0。doge-code の develop 61cb192 の隔離クローンと専用 DGC_STATE_ROOT で3回検証。Claude Code 2.1.358 と codex-cli 0.180.0 が monitor.rs の同じ位置に any と all のテストを並列追加。両方を個別コミット後に conflict を検出。専用 worktree の解決担当は順に Codex、Claude、Codex。Claude の Edit は内容を確認して個別に許可。権限待ちから同じ操作で再開。
  - 隔離先で信頼した validate_join が両テストの存在と verify.sh test parallel_conflict_ の成功を確認、続いて Claude が自動起動して両テストの内容を確認。3回とも complete。修正版で依存元2件を直接の親に持つこと、元の作業ツリーが clean なことを確認。最終版で daemon 再起動後の再実行も同一 ID、合計12 Run のまま、保留権限0。別チェック名での再実行を拒否。
  - 独立レビューと再確認（概算6.2万トークン）で失敗後の再試行、手動統合と解決済み予約の区別、検証条件の固定、列挙できない競合、Git 処理の時間制限、未解決指摘の再照合、表示の修正を確認。workflow_resolution は当初 ready で失敗、修正後成功。workflow 7件、milestone_integration_conflict 1件、rust 1330件、guidance 40件成功。macOS 未実施。

- 2026-12-30 同一ファイルの競合解決と依存タスクの順次統合（codex/workflow-conflict-recovery → develop）。Linux、Rust 1.99.0、Git 2.98.0、Claude Code 2.1.358、codex-cli 0.180.0。doge-code の develop 770884f をローカルに隔離クローンし、専用 DGC_STATE_ROOT で検証。
  - runs wait の JSON だけではタスクと作業ツリーを特定できなかった。workflow の並列2ステップで Claude が task_id、Codex が workspace_id を monitor.rs の同一行に追加。実行は約20秒重複。未コミット時と競合時に後続の予約が拒否され、元の両作業ツリーは変更なし。
  - 停止済みの片方の作業ツリーで Git マージを開始し、Codex が競合を解決。両方の ID と既存フィールドを確認して2親のマージコミットを作成。daemon 再起動後、同じ request ID で再開。Codex が回帰テストを追加し、コミット後に Claude が README を更新。各段階で先行コミットの祖先関係とツリーの一致を確認。編集申請は個別に許可。
  - 全4ステップ成功。runs integrate の guidance が passed、統合ツリーと最終ステップの内容は一致。再起動後の再実行で重複予約なし。修正版で全4件の task_id、workspace_id、attempt_id、agent_id、run_id を照合。先行コミットを変更すると stale_dependencies になり、古い request ID の再利用を拒否。
  - ID 照合テストは修正前に失敗、修正後に成功。競合からの復帰と重複防止を既存テストに追加。独立レビュー・再確認（概算2.7万トークン）で merge.ff=only による失敗を再現しテストの Git 設定を隔離、README の再試行条件を修正。rust 1329件、guidance 40件成功。macOS 未実施。

- 2026-12-30 doge-code 自身で並列開発と相互レビューを実施（codex/parallel-task-attention → develop）。Linux、Rust 1.99.0、Claude Code 2.1.358、codex-cli 0.180.0。develop 18624bb の隔離クローン、専用 DGC_STATE_ROOT、別々の管理 worktree を使用。
  - 実行2枠に対して3件目を投入し、capacity 行に task_id がなく、needs_verification 行では JSON にあってもテキストから抜ける現象を確認。初回ターンは約24秒重複。Claude が表示側、Codex がキュー側のテストを追加し、両方の失敗を確認。
  - 双方の task review が changes_requested を返し、指摘内容を確認して task send で元の担当に返した。Claude は format_item、Codex は Run 試行行の task_id を修正。各 worktree の必須チェックは guidance。再チェックと相互再レビューで両方 approved、再起動後も complete。task drive の観測出力はレビュー込みで各4,191、3,686トークン。Claude の編集と差分読み取りは個別に許可。
  - 統合版で読み取り専用3件を2枠に投入。通常・watch のテキストと JSON で待機中の ID を照合し、枠解放後に同じ ID で自動実行、3件成功。専用 daemon の再起動後に保留権限・使用枠・待機数は0。
  - 統合差分にテキスト出力の結合テストも追加。独立レビュー（概算1.8万トークン）指摘なし。monitor_attention_task_id と operations_run_filter_and_wait_preserve_pending_and_queued_tasks 各1件、attention 8件、rust 1329件、guidance 40件成功。macOS 未実施。

- 2026-12-30 Claude Code 2.1.358 と codex-cli 0.180.0 の相互レビュー実機確認（Linux、Rust 1.99.0、develop 673af44、codex/cross-review-verification）。専用 DGC_STATE_ROOT と一時 Git を使用。起動直後に workspace path が失敗したため、ID 予約と作業ツリー作成の順序、相互レビューの手順を README に追記。実装変更なし。
  - 別々の worktree で両者がページ数計算の切り捨てを整数の切り上げに修正。Claude の Edit と Codex の fileChange を記録で確認。各5ケース成功後、相手の新規セッションによる独立レビューで両方 approved、complete。
  - 追加検証で両方の作業ツリーに size が1なら常に1を返す誤りを手動で注入。既存5ケースは通るが、双方のレビューが pages.py の3行目を指摘。task drive で元の担当に戻し、双方が再修正して再レビューで承認。Claude の編集・読み取り申請は対象と内容を確認して個別に許可。セッション許可なし。
  - daemon 再起動後も両方 complete、各2ターン、レビュー各3件、保留権限なし。両方で total 0〜200、size 1〜50 の10,050通りを divmod と照合し成功。macOS 未実施。
  - 独立レビュー・再確認（概算1.5万トークン）で、既存承認を再利用する drive と明示的な新規レビュー、権限 ID の確認方法を区別。guidance 40件成功。

- 2026-12-30 M23〜M26 実機検証と修正（codex/real-provider-development → develop）。M26 #238 はマージ後 CI 対象6件成功。Linux、Rust 1.99.0、Claude Code 2.1.358、codex-cli 0.180.0、一時 Git と専用 DGC_STATE_ROOT で検証。macOS は未実施。
  - M23 は未信頼チェックの停止、古いスナップショットの拒否、最終コミット、チェック、独立レビューを確認。Codex は加算の修正を実行し、読み取りを指定した Claude の提案は手動で反映。両方の最終レビューは Codex で完了。Claude の権限要求は許可せず、拒否・中断を検証。
  - 最終レビューの利用量漏れ（修正後は再実行でも 583 + 542 = 1125）、権限待ちの誤判定（pending）、単発レビューの停止前に task wait が戻る競合を修正。実機で中断直後の再レビューとチェック完了を確認。生成計画では後続のないタスクへのコミット指示を外し、未開始の旧 digest は拒否、開始済みの承認内容は維持。新計画の完了と旧計画の再起動後の重複防止を確認。
  - M24〜M26 は両プロバイダーで tmux から登録・起動、検索、差分、ログ、daemon 再起動後の文脈継続、履歴、復元、fork を確認。行引用と画像パスは Enter まで未送信。ログの行位置、エディター引数（検査用コマンド）、端末の cwd を確認。画像はパス参照のみ。
  - 独立レビューと再確認（概算2.58万トークン）でレビュー対象ターンの一致と承認済みプロンプトの照合・表示を修正。m23_ 5件、m19_ 3件、m20_ 5件、attention 7件、rust 1328件、guidance 40件成功。

- M26 codex/m26-context → develop。ファイルツリー、本文検索、行引用、画像のパス参照、ログ位置、外部エディターと端末を追加。M25 #237 はマージ後CI対象6件成功。独立レビュー（概算2.2万トークン）で引用後の連続Enter、対象変更、空行、時刻付き診断、tmuxキー競合を修正、再確認。偽Claudeとtmuxで範囲・画像パスの下書き、送信なし、エディター引数、端末cwdを検証。m26_ 7件、tui:: 388件、rust 1326件、guidance 40件、tui-deps成功。実機とmacOS未実施。

- M25 codex/m25-checkpoints → develop。gitの一時index、ターン履歴、復元とforkを追加。先行M24 #236はマージ後CIも対象6件成功。偽Claudeと一時Gitで m25_ 3件成功。独立レビュー（概算3.94万トークン）で追跡を外した除外ファイル、特殊なindex、gitlink、置換参照、長いUTF-8と追加指示の扱い、テストの履歴順序を修正、再確認。rust 1319件、guidance 40件、msrv、tui-deps成功。実機、macOS未実施。

- M24 codex/m24-task-tui → develop。TUIから単独タスクを開始、停止後の入力、検索、差分、ログを確認。独立レビュー（概算2.45万トークン）で選択先の固定、送信失敗時の下書き退避、貼付けと表示領域を修正し、再レビュー済み。m24_ 8件、tui:: 382件と偽Claudeのtmuxで2ターンと別タスクの作成を確認。rust 1316件、guidance 40件、tui-deps 成功。実機とmacOS未実施。M23 #235 はマージ後CIも対象6件成功、macOSは停止設定。

- M23 codex/m23-development → develop。前後の利用量とスレッド、最終コミットの再検証、要対応一覧と計画の担当別状態を確認する。CLI・アダプタ・TUI共通の判定を対象とし、偽CLIで m23_ 4件、m19_ 2件成功。独立レビュー（概算4.1万トークン）で計画のスナップショット照合と実行中の過剰通知を修正し再確認済み。rust 1308件、guidance 40件成功。実機とmacOS未実施。

- 2026-12-29 [M22](../superpowers/plans/2026-12-29-orchestrator-m19-m22.md) ops の検索、目標・予算・通知、テンプレート、古い Run と検証記録の保持期間管理を追加。ユーザー専用 run.retention で対象を再確認し、情報を削除せず JSON をコンパクト化。レビュー指摘の未確認停止、予約段階の欠測、保管索引のページ化を修正し、再レビュー済み。m22_ 5件、rust 1304件、guidance 40件成功。規模検証は計画末尾に記録。実プロバイダー・macOS 未実施。M19 #231、M20 #232、M21 #233 は develop にマージし、各 PR とマージ後 CI の対象6件成功、macOS ジョブは既存の停止設定。M19〜M22 の独立レビュー計約6.1万トークン（各担当の概算）。

- 2026-12-29 [M21](../superpowers/plans/2026-12-29-orchestrator-m19-m22.md) publish に管理ブランチの Git 操作、PR プレビューと作成、失敗・指摘の修正 Run、マージ後の整理を追加。実 GitHub 投稿を行うテストは用いず、偽 gh と一時 bare リポジトリで確認。レビュー指摘の親子 pathspec の誤追加と CI 待ちの指摘対応を修正、再レビュー済み。m21_ 1件、rust 1299件、guidance 40件成功。実プロバイダー・macOS 未実施。

- 2026-12-29 [M20](../superpowers/plans/2026-12-29-orchestrator-m19-m22.md) task drive と plan apply --until-blocked を追加。再送は行わず、継続時は最新ターン、スナップショット、利用量を照合。レビューで判明した別の枝の失敗中に後続を開始する問題を daemon の事前評価で修正、再レビュー済み。3担当の再開を含む m20_ 5件、rust 1298件、guidance 40件成功。実プロバイダー・macOS 未実施。

- 2026-12-29 [M19](../superpowers/plans/2026-12-29-orchestrator-m19-m22.md) 計画生成、承認、担当範囲、workflow の分離実行と親からの結果表示を追加。m19_ 2件成功。担当範囲は指示と事後確認。レビュー指摘の ID 衝突時の誤集約を保存済み digest の照合で修正、再レビュー済み。rust 1293件、guidance 40件成功。実プロバイダー・macOS 未実施。

- 2026-12-29 M16〜M18 の個別レビューと再レビュー（codex/development-m16-m18 → develop）。M16 は現行の信頼済み設定との照合、ログのページを越えたターン判定、PR 紐付け中の追加投入の排他。M17 は専用 worktree 内の基準解決、大きなコミットの引き継ぎ、初回失敗後の権限待ち。M18 は旧レビューの履歴表示、送信失敗時の下書き保持、Codex の threadId / turnId が欠落・不一致の通知の除外。再レビューの追加指摘まで対応。端末記録を更新。Linux で rust（1291件成功、補助用3件 ignored）、guidance 40件、tui-deps、msrv（Rust 1.94.0）、git diff --check が成功。

- 2026-12-29 M16〜M18 完了。Linux、Rust 1.99.0、cargo fmt --all と bash scripts/verify.sh rust（fmt、Clippy、1281件成功、補助用3件 ignored）、guidance（40件）、tui-deps、git diff --check が成功。実プロバイダーと macOS は未実施。
- 2026-12-29 M16〜M18 最終レビューの指摘5件を再現し修正。削除後の旧承認復活、未確定な回答と配列形式、追加指示の終了待ち、端末縮小を検査。m16_ 5件、m17_ 2件、m18_ 10件、input_shows_permission_hint 2件が成功。偽 CLI と一時 Git で再試行、古い試行の拒否、クリーンな HEAD の引き継ぎ、未コミット変更の保持を確認。

- 2026-12-29 [M18](../superpowers/plans/2026-12-29-orchestrator-m16-m18.md) Codex の質問・計画・推論強度、Markdown の強調、改行と補完、未追跡ファイルの本文表示、独立レビューの開始と結果表示を追加。[端末記録](development-screen.txt)。m18_ 10件、tui:: 370件、codex_ 47件が成功。実サービス、macOS は未実施。

- 2026-12-29 [M17](../superpowers/plans/2026-12-29-orchestrator-m16-m18.md) 単独タスク開始、追加ターン、検証、独立レビュー、再起動後の履歴と変更失効を m17_ で確認。Clippy、guidance 40件、workflow.toml dry-run 4段階が成功。

- 2026-12-29 [M16](../superpowers/plans/2026-12-29-orchestrator-m16-m18.md) protocol 12。旧版で回帰3件の失敗を確認。修正後 m16_ 3件、m15_ 2件、health_ 6件、run_review 14件、workflow 3件が成功。

- 2026-12-29 M15。ローカルの user CLI から gh を読み取り専用で利用。PR と Run の関連だけを保存し、レビュー本文と生ログは保存しない。SHA、イベント、チェック、ステータスを照合し、修正案と整理候補を表示。

- 2026-12-29 M14。手動進行のワークフローを永続化し、依頼キーから Run と試行を再構築。確認は呼出し単位で、停止・取消は次の投入を抑止。検証・レビュー・統合ゲートと [TUI の端末記録](workflow-screen.txt) を追加。

- 2026-12-29 M13。統合 worktree ID をキーに元の基準、各試行の HEAD、統合 HEAD と検証履歴を保存。信頼済み設定とスナップショットで照合し、元のレビュー指摘を参照可能にする。

- 2026-12-29 M12。通常 run / send の受付を user 専用の新 RPC に分離。依頼 ID と入力はハッシュ化し、実行前に照合用の記録を保存する。終了記録の欠落時は unknown を維持し、同じキーで再投入しない。

- 2026-12-29 [M11〜M15](../superpowers/plans/2026-12-29-orchestrator-m11-m15.md) M11。上限到達時の未起動2件が停止未確認で2枠を占めることを再現。起動宣言を live 内の最終確認後に移し、待ち行列と枠の照会を追加。旧世代に停止証拠がない場合は保留を維持する。

- 2026-12-29 M7〜M10 の PR 前レビュー。実装に追加コミットを入れて再起動後に同じ依頼 ID で確認すると、変更前のレビューで完了する問題を再現。ワークフローの後続ステップを、取り込んだ依存元の試行 ID とコミット ID に結び付けた。変更後は新しい依頼 ID が必要。依存元の稼働確認からコミット確定までスクリプト開始も排他し、確定したコミットだけを統合する。通常の Run での受領結果の再取得は維持。再レビューで2件の解消を確認。Rust 1.99.0 で milestone_ 9件、rust（fmt、Clippy、1,251件）、guidance 40件、msrv 1.94.0 が成功。

- 2026-12-29 チャット「8. 推奨する開発ロードマップ」の M7〜M10。#223 の差分ページング、送信キュー、要対応一覧、検証履歴、独立レビュー、MCP 待機を利用。M7〜M10 の追加実装と Linux 検証を完了。新規コマンド使用前にクライアントとデーモンを同じビルドに更新し、デーモンを再起動する。
  - M7 は停止後の再開判断を CLI で確認し、診断だけでは起動・再送しない。
  - M8 は各ターンの変更とレビュー指摘、実際の検証結果、並列タスクの重複を比較。証拠の欠落を成功とみなさない。
  - M9 は役割・分離・同時数・依存関係を検査し、統合は使い捨て可能な専用 worktree で行う。
  - M10 は明示的なワークフロー実行、予定変更と連続失敗の通知、保存容量管理、SSH 経由の運用。新規 RPC は認可テストと fake provider で検証。
  - Rust 1.99.0、実 CLI を PATH から除外。対象テスト health_ 6件、run_review 14件、schedule 58件、heartbeat_create_ls_rm_round_trip 1件、socket_auth 21件、parallel_runs 8件、queue_control 2件、monitor_changes 2件、milestone_ 9件が成功。最初に誤った heartbeat のフィルターで0件になり、正しい名前で再実行。
  - cargo fmt --all、bash scripts/verify.sh rust（fmt、Clippy、1,251件成功、補助3件は通常対象外）、guidance（40件）、msrv（1.94.0）、tui-deps が成功。README の TOML を dry-run し、4段階を確認。別の一時状態のソケットに接続し、[52列の tmux 表示](remote-screen.txt)を記録。実プロバイダー、別ホストへの SSH、macOS は未検証。

- 2026-12-29 監督改善の最終レビュー対応。単一ファイル表示で開始行が省略されるケース、レビュー中の別指示混入、完了後の自動停止による通知重複を再現し、修正。保留キューは旧版での自動送信も防止。偽プロバイダーの [端末記録](supervision-screen.txt) に失敗・成功の併記を追加。
  - Linux、Rust 1.99.0、実 CLI を PATH から外し、bash scripts/verify.sh test の run_review（12件）、monitor_changes（2件）、queue（35件）成功。途中で再ビルドと重なった全体実行で夏時間テストの自己起動が ENOENT。単独再実行と最終版の cargo fmt --all、bash scripts/verify.sh rust（fmt、Clippy、1,231件成功、補助3件は通常対象外）、guidance（40件）、tui-deps を確認。実サービスと macOS は未検証。

- 2026-12-29 監督改善5件の統合検証。Linux で Rust 1.99.0、実 CLI なしの PATH、RUST_TEST_THREADS=2。cargo fmt --all、bash scripts/verify.sh rust（fmt、Clippy、1,229件）、guidance（40件）、tui-deps が成功。マージ #203〜222 を一時複製で再生し、全ページの連結、ファイル一覧、各変更の先頭・末尾ファイルの内容と先頭行番号が Git と一致。実サービスと macOS は未検証。導入時は protocol 11 にそろえて daemon を再起動。

- 2026-12-29 `codex/orchestrator-supervision` [監督改善計画](../superpowers/plans/2026-12-29-orchestrator-supervision.md) 5/5 独立したレビューと検証結果の一覧。
  - review request / show は元と同じ作業場所で1ターンの別会話を起動し、送信直前と表示時に照合する。review checks は最大32種類。旧1件形式との互換性、偽 Claude → Codex、起動中の変更、再起動と再実行を含め run_review 11件、socket_auth 21件、Clippy 成功。

- 2026-12-29 `codex/orchestrator-supervision` [監督改善計画](../superpowers/plans/2026-12-29-orchestrator-supervision.md) 4/5 MCP のターン識別と複数待機。
  - 履歴の連続性から最新の結果と成功回答に別々の ID を返す。wait_agents は最大8子孫を250ms間隔で確認し、any/all とも承認待ちを優先。bash scripts/verify.sh test answer_outcome 7件、cargo test --locked -p dgc-cli --test mcp 33件成功（補助プロセス用3件除外）、Clippy 成功。

- 2026-12-29 `codex/orchestrator-supervision` [監督改善計画](../superpowers/plans/2026-12-29-orchestrator-supervision.md) 3/5 要対応一覧と監視。
  - CLI と TUI が同じ集計処理を使用。通知は明示起動の5秒ごとの監視で、既存の権限ベルは維持。monitor_ 9件、permission_bell 2件、Clippy、tui-deps 通過。Linux で偽 Claude の失敗と差分2ページ目を [端末記録](supervision-screen.txt) で確認。

- 2026-12-29 `codex/orchestrator-supervision` [監督改善計画](../superpowers/plans/2026-12-29-orchestrator-supervision.md) 2/5 送信キューの管理。
  - 利用者限定の agent.queue、個別ID、再開プレビューと保留を実装。旧キューは初回管理時にIDを保存し、プレビューでは変更しない。停止中は live の排他、稼働中は actor が直列化。保存失敗、同文2件、旧形式、再起動と明示解放を確認。queue 35件、socket_auth 21件、Clippy 通過。

- 2026-12-29 `codex/orchestrator-supervision` [監督改善計画](../superpowers/plans/2026-12-29-orchestrator-supervision.md) 1/5 差分の照合とページ表示。
  - Linux、Rust 1.99.0。run_review 8件成功。隔離した複製で #203〜222 の20件すべてに snapshot が付き、各ページをつないだバイト列が Git と一致。手動端末記録は第3段階と合わせる。

- 2026-12-28 `codex/answer-turn-outcomes` → `develop`（起点 `5590b15`）。受け入れ条件は、MCP の `get_agent`・`wait_agent` と引き継ぎで、失敗・中断・結果不明の出力を直近の正常な回答に採用しないこと。候補がなければ空欄とする。
  - 偽プロバイダーと合成履歴で、中断・結果不明の下書きが MCP に返る、失敗・実行中の出力が引き継ぎに入る、同じページ内の欠番を見落とす問題を再現。daemon の `answer.rs` に選択と文字列の組み立てを集約。ターンの開始から最初の完了まで連番と所属を照合し、成功・エラーなし・レート制限なしを確認する。
  - ID がない旧履歴は、引き継ぎに限り完了記録がない断片も従来どおり扱う。完了記録があれば成功を要求する。MCP の4ページ・先頭16 KiB、引き継ぎの制御文字除去・末尾4 KiB、保存形式と RPC は維持する。
  - 独立レビューの2件を再現。新しいターンの開始直前にある同一 ID の入力断片を前ターンから分離し、旧履歴の回答を維持する。MCP はページ間の欠番で走査を打ち切らず、欠番をまたぐターンだけ除外して、前ページの連続した成功回答を探す。
  - 再レビューで追加指摘なし。Linux、Rust 1.99.0、実 CLI を PATH から外し `RUST_TEST_THREADS=4` で `bash scripts/verify.sh test answer_outcome`（7件）、`test handoff`（33件）、`cargo test --locked -p dgc-cli --test mcp`（30件）、`cargo fmt --all` と `bash scripts/verify.sh rust`（fmt、Clippy、1,215件成功、子プロセス用3件は通常対象外）通過。実サービスと macOS は未検証。

- 2026-12-28 `codex/event-history-identity` → `develop`（起点 `4dbddb6`）。受け入れ条件は、別エージェントのイベントが履歴表示・引き継ぎ・ページ検索・連番復元・再起動後のターンと権限要求の復旧に混ざらないこと。
  - 合成ログで6件再現。別の指示・回答が引き継ぎに混ざり、11番からのページが251番に飛び、別の最大連番で追記できなくなった。別のターン開始が未回答要求の走査を止め、要求内の ID 不一致も読み書きで受理していた。
  - EventHistory が対象 ID を保持し、両世代の順読み・逆読み・検索でイベントと権限要求の ID を照合。不一致行は破損行と同様に読み飛ばし、復旧時の走査バイト数には含める。EventLog は不一致の権限要求の追記を世代交代前に拒否する。既存ファイルの一括修復、保存形式と RPC の変更は行わない。
  - 独立レビューで追加指摘なし。Linux、Rust 1.99.0、実 CLI を PATH から外し `RUST_TEST_THREADS=4` で `bash scripts/verify.sh test event_identity`（6件）、`test handoff`（30件）、`test restart`（19件）、`cargo test --locked -p dgc-daemon --test events_log`（17件）、`cargo fmt --all` と `bash scripts/verify.sh rust`（fmt、Clippy、1,208件成功、子プロセス用3件は通常対象外）通過。実サービスと macOS は未検証。

- 2026-12-28 `codex/schedule-dispatch-state` → `develop`（起点 `91fd40c`）。受け入れ条件は、排他待ち後の時刻で作成・再開・定時実行を判定し、ハートビートは確認したワークスペースの待機中のエージェントだけに送ること。
  - テスト時計で待機中の期限到達、猶予超過、時計の巻き戻りなど5件、偽プロバイダーで保存状態の遅れによる送信漏れ、記録欠落による登録終了、ワークスペース不一致時の誤送信を再現。ScheduleManager はロック取得後に現在時刻を読み、明示時刻のテスト用 API は維持する。
  - AgentManager で実行中のエージェントと保存記録を照合し、確認した送信先を保持する。記録欠落・ワークスペース不一致・終了状態との矛盾では定時の予定を消費せず、手動はエラー。送信時にも待機中か再確認する。RPC、保存形式、権限処理に変更なし。
  - 独立レビューの2件を3つのテストで再現。定時・手動の時刻取得を対象確認後に移して待機時間を含める。送信中のチャネル切断時は再開先へ再送せず、登録終了の判定前に実行状態と記録を再照合する。既に保存した定時の処理済み時刻は戻さない。
  - 再レビューで追加指摘なし。Linux、Rust 1.99.0、実 CLI を PATH から外し `RUST_TEST_THREADS=4` で `bash scripts/verify.sh test dispatch_state`（12件）、`test schedule`（53件）、`cargo test --locked -p dgc-daemon --test schedule`（45件）、`cargo fmt --all` と `bash scripts/verify.sh rust`（fmt、Clippy、1,202件成功、子プロセス用3件は通常対象外）通過。実サービスと macOS は未検証。

- 2026-12-28 `codex/restart-permission-history` → `develop`（起点 `ae8a58f`）。受け入れ条件は、異常終了後の復旧で追記したイベントがログの世代交代や走査上限を引き起こしても、復旧開始時に確認できた未回答の権限要求に取消を記録すること。連番の上限ではパニックや巻き戻しを防ぎ、他のエージェントの復旧を続けること。
  - 一時状態と合成ログで3件再現。結果不明の追記で前世代の要求が失われるケース、768 KiB の走査範囲から要求が押し出されるケース、最大連番の次の追記でのオーバーフロー。AgentManager で追記前にターンと要求を確認し、停止までに必要な連番の空きを検査。EventLog の各追記でも加算を検査する。走査上限、Starting の除外、保存形式、RPC は維持。
  - 独立レビューで復旧途中の再停止時に取消対象を失う可能性が指摘された。取消が必要な場合に限り、現行ログを同じディレクトリの 0600 一時ファイルへストリームコピーし、ターン結果と全取消を加えて同期後に一括置換する。古いハンドルは破棄し、次の通常追記で世代交代を判定。現行ログと追記分の一時容量が必要。
  - 再レビューの残存コピーによる容量不足の指摘に対応。復旧専用の `.events.jsonl.recovering` が残っていれば、所有者が同じ 0600 の通常ファイルでリンク数が1の時だけ次の試行で回収する。リンクを拒否し、無関係なファイルを維持するテストを追加。
  - 最終再レビューで追加指摘なし。Linux、Rust 1.99.0、実 CLI を PATH から外し `RUST_TEST_THREADS=4` で `bash scripts/verify.sh test restart_history`（6件）、`test restart`（18件）、`test store`（24件）、`cargo test --locked -p dgc-daemon --test events_log`（15件）、`cargo fmt --all` と `bash scripts/verify.sh rust`（fmt、Clippy、1,190件成功、子プロセス用3件は通常対象外）通過。実サービスと macOS は未検証。

- 2026-12-28 `codex/schedule-clock-rollback` → `develop`（起点 `ebd01d6`）。受け入れ条件は、時計が戻っても同じ定時実行を繰り返さず、未処理の予定は再計算でき、手動実行で定時実行を消費しないこと。
  - 修正前に一時環境と偽プロバイダーで3件再現。時計を1秒戻すと同じ予定で2回起動した。起動直前の保存内容を復元しても重複し、ハートビートは一時停止と再起動後の再開で送信済み時刻を選んだ。
  - Store と ScheduleManager で定時実行の処理済み時刻を次回時刻と一緒に保存し、発火前の保存が失敗したら両方を元に戻す。一時停止・再開・手動実行・再起動後も保持する。RPC と CLI の JSON に保存用の項目は追加しない。
  - 独立レビューの2件を再現して修正。旧版で次回時刻が既に巻き戻っていた場合、予定より遅く実行された履歴を定時実行の根拠に使う。古い次回時刻を修復するときは処理済み時刻の直後の予定を求め、期限ちょうど、120秒後、121秒後に通常の猶予を適用する。
  - 再レビューで追加指摘なし。Linux、Rust 1.99.0、実 CLI を PATH から外し `RUST_TEST_THREADS=4` で `bash scripts/verify.sh test clock_rollback`（8件）、`test schedule`（45件）、`cargo test --locked -p dgc-daemon --test schedule`（42件）、`cargo fmt --all` と `bash scripts/verify.sh rust`（fmt、Clippy、1,184件成功、子プロセス用3件は通常対象外）通過。実サービスと macOS は未検証。

- 2026-12-28 `codex/store-record-identity` → `develop`（起点 `292572a`）。受け入れ条件は、ファイル名と保存 ID の不一致で別のワークツリーを削除したり別プロジェクトで作業場所を作成したりせず、削除済みスケジュールのコピーを再起動時に実行しないこと。所属を確認できないワークスペースがあればプロジェクト登録を解除しない。
  - 一時 Git リポジトリと偽プロバイダーで修正前に4件再現。Store で project、workspace、agent、schedule の個別取得と一覧の ID 照合を共通化。不正な記録は通常の一覧とスケジュール復旧では除外し、個別取得では拒否する。project rm は全ワークスペース記録を検証し、確認できなければどのプロジェクトでも中止する。保存形式と RPC は変更しない。
  - 独立レビューの2件を追加テストで再現。ID 不一致のエラーに絶対パスを含めず、agent.get では従来どおり要求したファイル名とエラー種別を返す。`.purging-` の除外は agents ディレクトリに限定し、同じ接頭辞のワークスペース記録も登録解除時に照合する。
  - 再レビューで追加指摘なし。Linux、Rust 1.99.0、実 CLI を PATH から外し `RUST_TEST_THREADS=4` で `bash scripts/verify.sh test record_identity`（6件）、`test store`（24件）、`test purge`（23件）、`cargo fmt --all` と `bash scripts/verify.sh rust`（fmt、Clippy、1,176件成功、子プロセス用3件は通常対象外）通過。`bash scripts/verify.sh guidance`（40件）も通過。実サービスと macOS は未検証。

- 2026-12-27 `codex/live-agent-lifecycle` → `develop`（起点 `a3093a2`）。受け入れ条件は、エージェントの保存記録が古い、欠けている、読めない場合にも、実行中の停止・ワークツリー削除・Run の作業場所の重複使用・スケジュールの二重起動を防ぎ、待機中の停止を妨げないこと。
  - 一時環境で修正前に5件再現。実行中でも drain が成功し、逆に idle でもタイムアウトした。稼働中のエージェントを見落として workspace archive が成功し、Run の retry が使用中の作業場所を受理し、承認待ちのスケジュールが再度起動した。
  - daemon の live に起動時の workspace ID と actor の状態を保持し、drain、Run の再利用判定、前回のスケジュールの稼働判定に使う。workspace archive は保存記録と稼働中の所属を照合し、矛盾があれば強制指定時も中止する。プロトコルは変更しない。
  - 独立レビューの3件について、一覧取得後、handoff 準備中、resume の排他待ち中に所属が変わる競合と、保存 ID がファイル名と一致しないまま別のエージェントを再開する問題を再現。対象選択時と起動直前の照合を追加。ID 不一致の記録は一覧では除外し、単体取得と purge の事前確認ではエラーにする。
  - 再レビューで追加指摘なし。Linux、Rust 1.99.0、実 CLI を PATH から外し `RUST_TEST_THREADS=4` で `bash scripts/verify.sh test live_registry`（9件）、`bash scripts/verify.sh test purge`（23件）、`cargo fmt --all` と `bash scripts/verify.sh rust`（fmt、Clippy、1,170件成功、子プロセス用3件は通常対象外）通過。実サービスと macOS は未検証。

- 2026-12-27 `codex/turn-recovery-guards` → `develop`（起点 `eeb2956`）。受け入れ条件は、再開の開始履歴を書けなくても復旧後に再試行でき、結果不明または完了履歴の保存失敗で次の入力や自動アーカイブに進まないこと。対象は daemon の再開処理と actor、CLI の結果表示。
  - 修正前に偽プロバイダーと一時ディレクトリで、再開失敗後の starting 残留、Codex の結果不明後のキュー送信、完了履歴の保存失敗後のキュー送信・自動アーカイブ・中断後の置換送信を再現した。
  - 再開の記録に失敗した場合は以前のレコードに戻す。通常の完了記録に失敗した場合はキューを残して停止する。中断が成立した場合は破棄を優先し、記録に失敗したら置換せずエラーを返す。Codex の結果不明時には Claude と同様に手動確認を待つ。
  - 独立レビューの2件を再現し、中断要求の応答より先に届いた結果不明の通知で置換を送る問題と、Run の停止要求を記録後に結果不明の通知を受けると履歴が中断でもエージェントが failed になる問題を修正。Run では台帳で確定した結果を状態遷移に使う。
  - Linux、Rust 1.99.0。実プロバイダーを PATH から外して `bash scripts/verify.sh test turn_recovery`（8件）通過。合成した Codex の完了通知で `wait` の終了コード5と `attention` のターン ID を確認。
  - 再レビューで追加指摘なし。`RUST_TEST_THREADS=4` で `cargo fmt --all` と `bash scripts/verify.sh rust`（fmt、Clippy、1,161件成功、子プロセス用3件は通常対象外）通過。実サービスと macOS は未検証。ストレージ障害でレコードの復元自体も失敗した場合は、復旧後に状態を確認する。

- 2026-12-27 `codex/agent-recovery-consistency` → `develop`（起点 `ecfca5c`）。受け入れ条件は、追加送信や置換を前の成功・中断と区別し、結果不明の入力を再送せず、保存できなかったアーカイブを成功と報告しないこと。
  - 修正前に一時環境で、追加送信の拒否後に `wait` が 0 を返す、送信中の停止や置換時の通信断で新しいターンが残らない、ログのローテーション失敗時に送信する、稼働中の archive の保存失敗を成功と返す、Run の初回拒否を結果不明とする問題を再現した。
  - daemon の actor と Codex アダプターを修正。独立レビューの2件を再現し、応答後の開始通知の ID 矛盾で running が続く問題と、応答前の不完全な通知を見落として再試行できる問題を修正。抑止中の ID、別スレッドの通知、履歴追記のみの失敗、レビュー送信の応答喪失もテストし、再レビューで追加指摘なし。
  - 初回の検証では PATH に実 CLI があり、起動時のバージョン照会が可能だった。実 CLI を除外する手順を開発ガイドに追加。プロバイダーとの会話は偽プロバイダーと記録・合成シナリオで確認。実サービスと macOS は未検証。
  - Linux、Rust 1.99.0。実 CLI を PATH から外し、`RUST_TEST_THREADS=4` で `bash scripts/verify.sh test dispatch_guard`（13件）と `bash scripts/verify.sh rust`（fmt、Clippy、1,153件成功、子プロセス用3件は通常対象外）が通過。

- 2026-12-26 ユーザーの指定で macOS の自動テストを一時停止。PR と push の CI では `test-macos-focused` のみスキップし、Linux の6ジョブは継続する。Mac での `bash scripts/verify.sh macos` は利用可能。PR #212 で一度発生した終了時スナップショット取得失敗の調査は保留。再開時は `.github/workflows/ci.yml` の当該ジョブの `if` 条件を外し、開発ガイドも戻す。

- 2026-12-26 `codex/orchestrator-correctness` → `develop`（`135777b`）。キューの保存失敗と再開後の二重送信、監視コマンドの結果を調査。修正前に隔離した偽プロバイダーで、保存失敗時の送信と破棄成功の誤報、アーカイブ後の `wait` の誤成功、Run の再開失敗が `attention` に出ないケースを再現した。
  - daemon は履歴とキューを保存してから送信し、破棄の保存失敗時は置換を送らず停止。CLI はアーカイブ前の失敗を保持し、ターン開始前の再開失敗も表示。独立レビューと再レビューで、書き込み前の終了の区別、拒否後のキュー復元失敗時の結果保持、表示条件と復旧手順の記述を修正した。
  - Linux、Rust 1.99.0 で `bash scripts/verify.sh test recovery_guard`（送信中のランタイム破棄を含む7件）、`test unexpected_exit_emits_exited_once`（両アダプター2件）、`rust`（fmt、Clippy、1,140件成功、子プロセス用の3件は通常の実行対象外）を確認。実プロバイダーは未使用。

- 2026-12-26 PR #210 マージ後の `develop`（`a8ac253`）で追加実機確認。両 CLI でログの世代をまたぐ取得とデーモン再起動後の履歴保持を確認。中継を使い、Claude の入力 ID 不一致・結合時の送信停止、Codex の外部中断時の未回答要求の解消と必須 MCP 起動失敗を確認。再現条件と残件は[検証記録](#検証記録)を参照。

- 2026-12-26 PR #209 マージ後の `develop`（`9d96b4b`）で実機確認を完了。`codex/verify-providers-209` で `dgc daemon status` の検証済みバージョンを Claude Code 2.1.358 と codex-cli 0.180.0 に更新。過去の通信記録には収録時のバージョンを残した。確認範囲と未確認項目は[検証記録](#検証記録)を参照。

- 2026-12-26 `codex/orchestrator-reliability` → `develop`（1495113）第1〜5段階のレビュー修正完了。独立レビューと修正後の再レビューを実施。偽プロバイダーで修正前に次の5件を再現し、修正後に通過。
  - Claude の中断待ち中の入力 ID 不一致、置換前後の結合結果、置換なしの中断後に遅れた不一致。結果を破棄する前に照合し、送信を止めて要確認を通知。中断済みターンの完了は二重記録しない。
  - 多数のキュー破棄に隠れた中断を `wait` / `attention` で取得。途中に履歴の欠落や新しいターンがあれば過去の完了を使わない。Run の再開後に失敗した追加ターンは元の試行と別に表示。
  - Linux、Rust 1.99.0 で `bash scripts/verify.sh test` の review_interrupt 3件、review_late_ 2件、monitor_ 5件、interrupt 56件、`rust`（fmt、Clippy、1,132件成功・補助3件対象外）、`tui-deps` 成功。この時点では実 Claude Code / Codex は未確認。プロトコル v10 のため導入時に daemon の再起動が必要。

- 2026-12-26 `codex/orchestrator-reliability`（起点 `develop` 1495113）第1〜5段階の実装・Linux 検証完了。第5段階では停止の期限待ち、再開候補の表示、ファイル・標準入力と送信後の追跡、agent / Run の絞り込み、worktree の削除前確認を追加。実行中の利用者の daemon は操作していない。導入時はプロトコル10に合わせて再起動が必要。
  - Rust 1.99.0。最終コードで `bash scripts/verify.sh test` の operations_ 5件、socket_auth 21件、archive 65件、`rust`（fmt、Clippy、1,127件成功・補助3件対象外）、`tui-deps` 成功。途中の並行ビルドで rustdoc が参照する rlib が一時的に見つからず、単独で一式を再実行して成功。`guidance` はガイド・ログ検査と Python 40件。リリース版でファイル入力、wait と runs wait、archive --dry-run --into、status --storage、停止完了を一時環境で確認。
  - マージ後に Codex の解消通知と Claude の中断時の入力の区別を Linux 実機で確認した。Codex の実験的質問形式は実記録を確認するまで保留。対象ごとのコマンドは [README](../../README.md#monitoring-and-waiting) を参照。

- 2026-12-26 第4段階完了。workspace.list に ID 指定とカーソル、Run 一覧にバイト上限付き一括取得、ログにファイル世代内の二分探索を導入。status --storage はファイルの論理サイズだけを集計。履歴は削除しない。Rust 1.99.0 の paging、parallel_runs、events_log、workspace、script_trust、rust（1,122件）、tui-deps と [再起動後の端末記録](paged-workspace-screen.txt) 成功。
  - 一時データでの release CLI 実測。400 Run の一覧は中央値 2,306.31 → 12.10 ms、7万行の末尾 --since は 75.17 → 3.33 ms。全件ログは単発 2.99 → 0.60 秒。3,001 workspace の一覧（1,200,268 bytes）・単体参照とも成功。保存形式の変更なし。単一の Run が通信上限を超える場合と、一覧のページ間の同時変更は別課題。

- 2026-12-26 第3段階完了。CLI の status / attention / wait / runs wait と TUI の ! 一覧。既存の run --follow の終了コードを維持。wait は agent が落ち着いた時点の直近結果、runs wait は初回取得時の試行 ID を確認。要確認・承認待ちは即時返却、期限切れでも作業を続行。Rust 1.99.0 で monitor_、schedule、permission、parallel_runs_tui、rust（1,119件）、tui-deps 成功。[偽プロバイダーの端末記録](attention-screen.txt)。実機・macOS は未確認。

- 2026-12-26 第2段階完了。再開・停止未確認の枠を元の試行とは別に表示し、作成前に失敗した worktree の再試行は開始時のコミットを維持。Codex の使用量は累積値の差分。再開直後、基準欠落、減少時は不明とする。記録済みの複数回呼び出しで 65,264 tokens を確認。Rust 1.99.0 で run_recovery、run_admission、parallel_runs、run_review、rust（1,114件）、tui-deps 成功。[偽プロバイダーの端末記録](run-slots-screen.txt)。実機・macOS は未確認。

- 2026-12-26 第1段階完了。プロトコル v10。非対応のセッション許可を隠し、CLI と daemon は要求を保留して拒否。Claude の結果を識別できない場合は要確認で終了し、未送信キューを維持。Rust 1.99.0 で `verify.sh test` の permission、interrupt、question_relay、claude_review_required と `rust`（1,111件）、`tui-deps`、`guidance`（40件）成功。[偽 Codex の端末記録](network-approval-screen.txt)。実プロバイダーと macOS は未確認。

- 2026-12-16 PR 6。#207 マージ後の develop `164c9b4`（CI 7 件成功）から `codex/run-admission` を分岐。
  - 最初に偽プロバイダで、上限 1 で通常 resume が 2 件成功し、再試行中の同じ worktree に旧 Attempt の agent も再開できる不具合を再現。
  - Run 所属判定を全試行に広げ、通常再開・レビュー再開・再試行の予約と起動を直列化。最新試行、停止確認、作業場所と空き枠を照合。通常再開と再試行、通常再開とレビュー送信の競合および daemon 強制終了後の古い停止証跡を回帰テストに追加。
  - 重点検証は `bash scripts/verify.sh test` の `run_admission`、`run_review`、`slot_recovery`、`parallel_runs`、`resume`、`socket_auth`。実 Claude / Codex は未確認。

- 2026-12-16 PR 5。#206 マージ後の develop `2f34cc2` から `codex/run-slot-recovery` を分岐。起動失敗と daemon クラッシュ後の実行枠の復旧に限定。通常 resume の制御統一や worktree 作成失敗の再試行は別件。
  - 最初に隔離した CLI テストを追加し、実行ファイル不在時に failed のまま stopping が続き、承認待ち 2 件で daemon を SIGKILL すると再起動後も両方の停止確認が false のままになることを確認。
  - spawn_registry と actor で起動の証拠を記録。既存の世代別プロセス回収後に ledger と runs が現行試行の停止だけを再照合する。クラッシュした試行の成否は不明のまま。自動再送せず、後続の別依頼は停止確認済みの枠だけ使える。
  - 重点検証は `bash scripts/verify.sh test slot_recovery`、`test ledger`、`test parallel_runs`、`test socket_auth`。初期化中の終了、明示再試行、実際の daemon 強制終了、証跡欠落・別試行・生存 PID による枠の保持を偽プロバイダと合成記録で確認。実 Claude / Codex は未確認。

- 2026-12-16 PR 4（WP10）。#205 マージ後の develop `9e575dc` から `codex/run-review` を分岐。PR 2 の TurnId、PR 3 の開始コミット・停止確認・起動枠、既存の Git 子プロセス管理とスクリプト信頼判定を再利用。
  - 最初に `scripts/test-run-review.py` で TUI の 2 作業開始 → 一方が承認待ち → 他方の成功を確認 → daemon 再起動 → 同じ Run の一覧と staged 差分を確認する手順を作り、差分表示がない状態で失敗を確認した。[Linux 端末記録](run-review-screen.txt)。再現はルートで `cargo build --workspace --locked` 後に tmux と `python3 scripts/test-run-review.py` を使用。
  - `agent/review` が差分と試行を照合し、script が証跡を保存。CLI の diff / review と TUI の D で確認。`bash scripts/verify.sh test run_review` 6 件と `test socket_auth` 21 件が通過。同じファイル数での内容変更、再開中の変更、終了時の差分、再起動、元の結果の維持、下書きと明示送信を確認。Linux の tmux でもプレビュー後の同一ファイル変更で送信を拒否し、下書きが残ることを確認。実 Claude / Codex と macOS 実端末は未確認。

- 2026-12-16 PR 3。PR 2（#204）のマージ後の develop `cd4062d` から `codex/parallel-runs` を分岐。WP11/12 はロードマップ上の計画で、複数待機や一括起動の独立した実装はこの時点では未収録。既存の WorkspaceManager、AgentManager、PR 1 の承認中継と PR 2 の台帳を利用。MCP の子、プロファイル、スケジュールの権限や待機方法は変更しない。
  - 受入条件は利用者が指定した共通 base の独立した作業が 2 件並行し、承認待ちと停止確認待ちを含む上限を守り、別作業を停止せず再起動後も履歴を確認できること。daemon の `agent/runs.rs` が起動と枠管理、workspace が git の照合、CLI の `runs` と TUI の `B` が開始・閲覧・停止・再試行を担当。
  - `bash scripts/verify.sh test parallel_runs` で 8 件、`test socket_auth` で 21 件通過。偽 Claude で 2 件の承認待ち、1 枠への制限、base の移動、停止対象の分離、別 agent の稼働・未追跡・staged・コミット済みの変更による再試行拒否、再送と復旧を確認。起動直後の停止信号を取りこぼす競合を修正した。[Linux 端末記録](parallel-runs-screen.txt)。実 Claude / Codex は未確認。
  - 次は PR 4。まず 2 件起動 → 一方は承認待ち → 他方の結果確認 → 再起動 → 復元した差分の確認をテストにする。開始コミット、検証証跡、利用量、指摘の下書きと送信時の再照合を扱う。

- 2026-12-16 PR 2。PR 1（#203）マージ後の develop `2807f1b` から `codex/turn-ledger` を分岐。受入条件は今回のターンに明示された結果だけを採用し、応答喪失や再起動でも同じ予約から二重起動しないこと。
  - provider と actor は TurnId と終了理由、protocol とイベントログは旧履歴の読み込み、store と AgentManager は Run / Task / Attempt の予約・起動・停止・復旧を担当。旧履歴・不明な終了は成功にしない。CLI / TUI のイベント表示を更新。[Linux 端末記録](turn-ledger-screen.txt)。
  - `verify.sh test ledger`、`test turn`、`test interrupt` で偽プロバイダとテスト用セッションを使用。古い試行の遅延完了、停止前後、保存失敗、応答喪失、ランタイムの破棄からの復旧を対象とした。Linux では隔離した daemon と偽 Claude でプラン確認待ちを作り、同じ agent / turn の合成 Running レコードを保存して daemon を SIGKILL。再起動後に要確認、停止未確認、結果不明 1 件、承認取消、再送なしを確認した。実 Claude / Codex は未確認。
  - 次は PR 3。既存 WP11/12 とこの台帳を使い、ユーザー起点の独立 worktree の並行実行、Run 用 RPC / CLI / TUI と明示的な再試行を追加する。

- 2026-12-16 PR 1（WP4/6 のうち承認待ちの確認）。WP3 は PR #202 でマージ済み。develop `1c2a44e` から `codex/permission-inbox` で作業。受入条件は 1 MiB 超でも一覧と詳細を取得でき、未読・失効・通信失敗で許可せず、別端末の解決や再接続でも件数と通知が正しいこと。
  - protocol / daemon は概要ページ、ID ごとの詳細と決裁時のセッション照合、client / CLI / TUI は全ページの取得・詳細表示・再接続時の再確認を担当。18 件の大きなプラン、カーソル削除、詳細エラー、旧 ID、質問と拒否を検証。[Linux 端末記録](permission-inbox-screen.txt)。実 Claude / Codex は未確認。次は PR 2（TurnId と Run / Task / Attempt の台帳）。PR 2 以降は未着手。
  - [PR #203](https://github.com/mopemope/doge-code/pull/203) の CI で、一覧の取得後に取り消された要求をテストが詳細取得する競合を確認。要求の検索は同じ一覧応答の種別と概要で行い、取り消し後の応答が NOT_FOUND になる検証を維持した。
  - Codex の中断エラー後も、新しい要求だけが概要に現れ、詳細はイベントと一致することを確認。`bash scripts/verify.sh test permission` は 117 件通過。同時検証時にタイムアウトした Claude の高負荷中断テストも、テストの並列度を 4 にして再実行し通過した。

- 2026-12-12 に develop `d9ba23e` で不足機能の調査を行い、[実装計画](../superpowers/plans/2026-12-12-orchestrator-gap-roadmap.md)を作成した。調査は読み取りのみの 3 本（プロバイダとの対話、長期運用と復旧、日常の作業の流れ）。
  - P0 として 2 件を見つけた。Claude の `plan` モードでは、auto mode の分類器が計画中のコマンドを承認し、権限中継を通らない（公式ドキュメントとコードで確認）。異常終了後に生き残った監督下のプロセスは、新しいデーモンを自動起動でき、その接続はユーザー扱いになる（実測）。
  - ユーザーは推奨順（WP1 → WP5 → WP2）と WP1 の方式 A を選んだ（決定事項 2026-12-12）。
  - WP1 は Task 1〜4 と独立レビューへの対応まで完了。すべての Claude 起動で plan 中の分類器承認を無効にする。明示した plan と `EnterPlanMode` 経由の plan を dgc 経由の実機で確認し、検証済みの Claude バージョンを 2.1.346 に更新した。権限モードの履歴は、設定で決まった初回モード、再開時のモード、未知のモードも表示する。計画書と WP1 は [PR #199](https://github.com/mopemope/doge-code/pull/199) で 2026-12-12 に develop へマージされた（`377be1a`、CI 7 ジョブ成功）。
  - WP1 の残る決定（`--mode` 省略時に明示的な `--permission-mode` を渡すか）は、2026-12-15 にユーザーが「manual を渡す」を選び、WP3 の Task 2 で実装した。
  - WP5（タイトル長の上限、記録の削除、一覧のページング）は Task 1〜4 完了。タイトル・ラベル上限、一覧ページング、ユーザー専用の明示 purge、保持期間を実装した。プロトコル 6 の適用にはデーモンの再起動が必要。[WP5 の計画](../superpowers/plans/2026-12-12-wp5-agent-purge-list-paging.md)。保持期間による自動削除は既定で無効（計画で決定）。独立レビュー対応を完了した。purge を対象ごとの排他と応答予算に変更し、成功したスケジュール実行の任意アーカイブ、一覧の遅延読み込み、起動時のバックグラウンド処理、購読終了を実装した。
    - 2026-12-13 の再レビュー対応を完了。中断したスケジュール実行は調査用に残す。purge の退避と記録削除の順序をディレクトリ同期で永続化し、起動時の復元をテストした。`dgc purge --dry-run` の人間向け出力を `would purge ID` と `N would be purged, M skipped (dry run)` に変え、削除したと読めないようにした。
    - WP5 の macOS CI で 28,000 件の purge が応答待ちの 10 秒を超えた。ディレクトリ同期を最大 256 件にまとめ、負荷テストの 2 つの purge 呼び出しには 120 秒の待ち時間を設定した。
    - WP5 は [PR #200](https://github.com/mopemope/doge-code/pull/200) で 2026-12-13 に develop へマージされた（`22d5b70`、macOS を含む CI 7 ジョブ成功）。
  - WP2（異常終了後の生存プロセスの収容）に着手した。[WP2 の計画](../superpowers/plans/2026-12-13-wp2-survivor-containment.md)。ユーザーは収容方式に「cgroup＋記録で段階的」を選んだ（決定事項 2026-12-13）。Task 1 完了。監督下の子への目印と自動起動時の環境整理を実装した。Task 2 完了。ソケットの bind 前に世代記録を照合して前世代を止め、確認済みの生存プロバイダがいれば resume を拒否する。Task 3 完了。Linux の委譲済み cgroup で子の移動、前世代の停止、残存 cgroup の接続制限を確認した。Task 4 完了。README・開発ガイドを更新し、実地確認でループの自動起動を防ぎ、後継デーモンの受付前に停止することを確認した。
    - 2026-12-14 の独立レビュー対応。Linux では後継デーモンを旧 cgroup の外へ移してから回収する。回収できない cgroup の接続制限と記録を次の起動へ引き継ぐ。稼働中の元デーモンと別ブートの記録を守り、世代ファイルを圧縮する。macOS と FreeBSD のビルド条件を修正した。
    - 2026-12-14 の再レビュー対応。現状態ルートの記録にある cgroup だけを移動・回収・接続分類の対象にした。Linux のプロセスグループ停止を修正し、凍結中の個別停止を実機で確認した。TUI のテストに明示的な起動ポリシーを渡す。
    - 2026-12-14 の最終確認で重要な指摘なし。WP2 は [PR #201](https://github.com/mopemope/doge-code/pull/201) で 2026-12-13 に develop へマージされた（`d5fc4ff`、macOS を含む CI 7 ジョブ成功）。
  - WP3（`AskUserQuestion` と `ExitPlanMode` の中継）は Task 1〜5 完了。[WP3 の計画](../superpowers/plans/2026-12-15-wp3-question-plan-relay.md)。Claude の起動と再開に、指定モードがなければ `--permission-mode manual` を渡す。ソケットプロトコル 7 で Claude の質問・計画と回答・理由付き拒否を中継する。CLI では `permit show` で内容を確認し、`permit answer` で質問に回答し、`permit deny --message` で理由を付けて拒否できる。TUI では権限ダイアログで質問への回答、計画の閲覧・承認、理由付き拒否ができる。Task 6 の文書と統括者の実機確認は完了。独立レビューの指摘を修正し、他所で解消された要求の通知、権限ペイロードの重複除去、回答案内と拒否理由の扱い、実測 wire の再生テストを追加した。再レビューでは理由欄からの拒否完了通知、「その他」の再読チェック、構造化できないデータの保持、CLI のラベルの引用に対応した。最終確認では応答失敗時に消えた要求にも、Esc を待つ通知を適用した。`permission.list` の応答予算は PR 1 で対応。プロトコル 7 への更新後はデーモンの再起動が必要。
- 監督プロセスからの Unix ソケット認可を導入した。2026-12-07 に実 Codex 0.174.0 の `workspace-write` 配下からの承認応答が `FORBIDDEN` になること、実 Claude 2.1.337 と実 Codex の MCP `create_agent` が親子として認可されることを確認した。macOS のコンパイルとテストは PR の CI で確認する。[ソケット認可の検証記録](#監督プロセスからのソケット認可)
- フェーズ A の M0〜M6 は実装済み。M6 の [PR #189](https://github.com/mopemope/doge-code/pull/189) は 2026-11-28 に develop へマージされた（`540b652`）。同 PR の macOS ジョブを含む 7 チェックは成功。
- マージ後の修正: 通常のエージェント作成・スケジュール登録・引き継ぎプレビューで、プロファイル解決後のモデル名を同じ規則で検証する。従来は不正なモデルでもスケジュールを保存でき、引き継ぎはプレビューに成功して実行時に失敗した。
- 検証（Linux、Rust 1.99.0）: 修正前に新規 2 テストがそれぞれ誤受理で失敗。修正後は `bash scripts/verify.sh test rejects_invalid_model` が 3 件成功、`bash scripts/verify.sh rust` が fmt・Clippy・792 テスト成功、`bash scripts/verify.sh guidance` が成功。ローカル検証では実プロバイダと macOS は未実行。
- 独立レビューで、README に明示モデルがプロファイルより優先されることを明記した。新規 2 テストはモデル検証のエラー文まで照合し、他のパラメーターエラーで通ることを防ぐ。
- M1 Task 12 の Codex 中断失敗を修正した。中断 RPC が失敗した場合も、ターン完了と回答済みの承認をエージェントの状態に反映する。レビュー対応で、中断時に取り消された承認の通知がバッファに残っていても、一覧に再登録されないようにした。
- M1 Task 11 の Claude 中断後のイベント順序を修正した。遅れて届く完了が次のターンを終了させず、取り消した権限を再提示しない。イベントチャネルが満杯でも中断応答を処理し、deny から応答待ちまで 20 秒の期限を共有する。
- PR #192 の CI で判明した Claude 出力の問題に対応した。通常時は reader の待ち行列が満杯になると読み取りを一時停止し、初期化と中断では専用の上限まで読み進める。中断時は最初の権限拒否を書き込む前に読み取りを再開する。
- M1 Task 14 の Claude 中断時の履歴順序を修正した。レビュー対応で、応答後の待ち行列の上限超過と連続中断に対応した。再レビューで、未開始かつ `still_queued: []` の場合も期限付きで待つよう戻した。Codex の自然完了と割り込み送信の競合も修正した。
- 優先度 1 の actor 終了・再起動時の後始末、優先度 2 の並行操作、優先度 3 の診断・開発時の検査はレビュー対応まで完了。
- Claude Code 2.1.334 と Codex CLI 0.173.0 の stdio を再記録し、検証済みバージョンを更新した。開始前中断とストリーミング中断の順序、Codex の再開後ターンと承認の選択肢を確認した。観測結果は下表と決定事項に記録した。
- wire 再記録のレビューで、Claude の各入力に UUID を付け、`still_queued` に列挙された旧入力を照合して追跡するようにした。猶予後に届く旧結果を抑止できることは、UUID が列挙された場合に合成テストで確認した。Part 2 では UUID 付きでも空配列の後に旧 `init` と旧結果が届き、いずれも 1 秒の猶予内だった。空配列で猶予を過ぎる場合の誤帰属リスクは下表に記録した。
- Part 2 の受け入れで、信頼済みの `dgc.json` を変更した場合の起動拒否を `script_file_changed` に揃えた。初回の未信頼は `script_untrusted`。両方に信頼コマンドの案内を表示する。
- Part 2 で Claude 2.1.334 と Codex 0.173.0 の dgc 経由の受け入れ A〜H を確認した。不正モデル、Claude の UUID 付き入力と開始前中断、MCP の親子承認、TUI の承認制限を確認済み。未観測の中断順序は下表に記録した。
- フェーズ A の保留項目のうち、Codex の `rpc_failed` のエラー文は 2026-12-27 に対応。idle 送信時の `user (queue)` は指定された送信モードの記録で、実際の送信結果は `sent`。表示は維持した。
- 2026-12-02 に読み取りのみの監査を 3 本行い、保留台帳に無い改善候補を優先度付きで記録した。高 2 のソケット認可は対応済み。高の残件は権限待ちの通知とログ前方ページの全走査。エージェントレコード削除と一覧の応答上限は WP5、デーモン異常終了時の生存プロセスは WP2 で対応した。[改善候補](improvements.md)

### フェーズ A の保留指摘の整理（2026-11-28）

下の M1〜M6 レビュー台帳は各レビュー時点の記録。再開時は次の順で扱う。

| 優先順 | 対象 | 判断と確認方法 |
|---|---|---|
| 1 | 中断・復旧（M1 Task 8、11、12、14） | Claude と Codex の中断・完了の競合、actor 終了時と再起動時の保留権限および live エントリの後始末は対応済み。 |
| 2 | 並行操作（M1 Task 13、M5 Task 2、M6 Task 2） | 対応済み。workspace archive とエージェント起動を排他し、tick/run/remove の直列化をテストで確認した。保存失敗後も schedule get/list はメモリを参照する。MCP の同時ツール呼び出し上限は 16 件。 |
| 3 | 診断・開発時の検査（M0、M1 Task 14、プロバイダー検出テスト） | レビュー対応まで完了。長い `DGC_STATE_ROOT` の診断、閉じた stdout と `script trust` の終了コード、バージョンテスト、Clippy の検査、実行ファイルを生成するテストの競合を修正した。 |
| 確認済み | フェーズ A の保留項目 | 2026-12-27 に Codex の RPC エラー文と idle 送信時の履歴を確認。 |
| 対応済み | M1〜M4 の履歴・表示、M6 の MCP とモデル名 | M2 で TurnStarted、M4 で履歴末尾取得とスナップショットの重複を修正。M6 最終修正でツール panic の応答、今回の修正で登録・プレビューのモデル検証を追加。 |
| 実機確認待ち | M1/M6 のプロバイダー依存の挙動 | Part 2 で両 CLI の不正モデル、再開後ターン、MCP の親子承認、中断順序を確認。PR #209 後に Claude の開始直後の入力置換と後続出力の遅延、Codex の拒否後の解消通知も確認した。PR #210 後に試験入力を使った Claude の入力 ID の結合・不一致、外部中断時の Codex の未回答要求の解消、必須 MCP 起動失敗を確認。未確認は Claude の通常の中断・置換での旧新 ID の結合・誤対応、Codex のターン継続中の自発的な要求取り下げ・管理ネットワーク承認・実験的な質問、macOS での実機動作。[検証記録](#検証記録)を参照。 |

### フェーズ B の設計準備

最初に決めるのは、別端末の SSH クライアントからホストの TUI を操作できればよいか、端末側に専用 UI が必要か。前者は既存の CLI/TUI をホストで起動できる。後者では端末側の認証、切断後の再接続、承認要求を最後まで読めたことの判定を設計する必要がある。

別 PC のローカルクライアントには、OpenSSH の Unix ソケット間転送も候補になる。デーモンが確認する peer UID はホスト側の接続プロセスに属するため、転送元ソケットのアクセス制御と SSH アカウントの選択が信頼境界に加わる。[OpenSSH ssh(1) の -L](https://man.openbsd.org/ssh#L)

方式を決める際は、デーモンのネットワーク待受ゼロ、接続先を取り違えたローカルデーモンの自動起動防止、承認待ちで切断しても未回答のまま再接続できることを受け入れ条件にする。プロバイダ資格情報はホスト側で扱う。フェーズ B の方式は未決定。

## マイルストーン

| M | 内容 | 状態 | 計画 |
|---|---|---|---|
| M0 | workspace 足場、検証/CI 対応 | 完了 | m0-scaffold |
| M1 | デーモン中核と CLI（`dgc-next`） | 完了（PR #184 マージ済み） | m1-daemon |
| M2 | TUI | 完了（PR #185 マージ済み） | m2-tui |
| M3 | 切替（旧 `src/` 削除、`dgc` に改名） | 完了（PR #186 マージ済み） | m3-cutover |
| M4 | プロファイル、使用量上限時の引き継ぎ（提案→確認）、前提修正 | 完了（PR #187 マージ済み） | m4-profiles-handoff |
| M5 | スケジュール、heartbeat、ワークスペーススクリプト（dgc.json + 内容の信頼確認） | 完了（PR #188 マージ済み） | m5-schedules-scripts |
| M6 | エージェント向け MCP（サブエージェント） | 完了（PR #189 マージ済み） | m6-mcp-subagents |

## タスク

### M0

| # | タスク | 状態 | コミット |
|---|---|---|---|
| 0 | 進捗表と AGENTS.md 入口 | 完了 | （計画と同じコミット） |
| 1 | Cargo workspace 化と新 crate の足場 | 完了 | `build(workspace): add orchestrator crate scaffold` |

### M1

| # | タスク | 状態 | コミット |
|---|---|---|---|
| 1 | プロトコル型 | 完了 | `feat(protocol): define orchestrator socket protocol types` |
| 2 | パス、設定、ロック、Store | 完了 | `feat(daemon): add state paths, config, lock and store` |
| 3 | イベントログ | 完了 | `feat(daemon): add per-agent event log` |
| 4 | 子プロセス管理 | 完了 | `feat(daemon): add process-group child management` |
| 5 | ソケットサーバー | 完了 | `feat(daemon): serve JSON-RPC over private unix socket` |
| 6 | クライアントと `dgc-next daemon` | 完了 | `feat(cli): add daemon lifecycle commands with autostart` |
| 7 | プロジェクトとワークスペース | 完了 | `feat(daemon): manage projects and worktree workspaces` |
| 8 | ProviderAdapter と AgentManager | 完了 | `feat(daemon): add agent state machine over provider adapters` |
| 9 | 実プロバイダの記録（手動・トークン消費あり） | 完了 | `test(daemon): record provider wire fixtures` |
| 10 | 偽プロバイダ | 完了 | `test(daemon): add scenario-replay fake provider` |
| 11 | ClaudeAdapter | 完了 | `feat(daemon): drive Claude Code over stream-json` |
| 12 | CodexAdapter | 完了 | `feat(daemon): drive Codex over app-server` |
| 13 | エージェント操作の公開（ソケットと CLI） | 完了 | `feat(cli): expose agent and permission commands` |
| 14 | M1 受け入れ（実 CLI 手動確認とドキュメント） | 完了 | `docs(orchestrator): complete M1 acceptance` |

### M2

| # | タスク | 状態 | コミット |
|---|---|---|---|
| 1 | デーモン側の前提修正（EventLog ハンドル上限、TurnStarted 記録） | 完了 | `fix(daemon): bound event log handles and record turn starts` |
| 2 | TUI の状態と更新（純粋部分） | 完了 | `feat(cli): add TUI state and update logic` |
| 3 | 描画 | 完了 | `feat(cli): render the TUI layout` |
| 4 | ランタイムと起動コマンド | 完了 | `feat(cli): run the TUI against the daemon` |
| 5 | M2 受け入れ（手動確認、画面記録、ドキュメント） | 完了 | `docs(orchestrator): complete M2 acceptance` |

### M3

| # | タスク | 状態 | コミット |
|---|---|---|---|
| 1 | ビルドと検証の切替（旧ランタイム削除、`dgc` に改名、スクリプト・CI） | 完了 | `refactor!: replace the legacy runtime with the orchestrator as dgc` |
| 2 | ドキュメントとガイダンスの切替（README、AGENTS.md、docs/ai、skills） | 完了 | `docs: describe dgc as the orchestrator and drop legacy guidance` |
| 3 | M3 受け入れ | 完了 | `docs(orchestrator): complete M3 cutover acceptance` |

### M4

| # | タスク | 状態 | コミット |
|---|---|---|---|
| 1 | 前提修正（末尾読み込み、送信モード、スナップショット合流、起動失敗時の初期プロンプト） | 完了 | `fix: tail history reads and other prerequisites for handoff` |
| 2 | 上限検知（アダプタ） | 完了 | `feat(daemon): detect provider usage limits` |
| 3 | プロファイル | 完了 | `feat: launch agents from named profiles` |
| 4 | 引き継ぎ（デーモン、CLI、TUI） | 完了 | `feat: suggest and run a handoff to another provider` |
| 5 | M4 受け入れ | 完了 | `docs(orchestrator): complete M4 acceptance` |
| 6 | M4 最終レビュー修正 | 完了 | `fix: stop treating Claude overage as a limit and refuse mismatched daemons` |

### M5

| # | タスク | 状態 | コミット |
|---|---|---|---|
| 1 | cron とローカル時刻 | 完了 | `feat(daemon): parse cron expressions in local time` |
| 2 | スケジュールと heartbeat（デーモン） | 完了 | `feat(daemon): run schedules and heartbeats` |
| 3 | スケジュールと heartbeat の CLI | 完了 | `feat(cli): manage schedules and heartbeats` |
| 4 | ワークスペーススクリプト（デーモン） | 完了 | `feat(daemon): run trusted workspace scripts from dgc.json` |
| 5 | スクリプトの CLI | 完了 | `feat(cli): trust, run and follow workspace scripts` |
| 6 | M5 受け入れ | 完了 | `docs(orchestrator): complete M5 acceptance` |
| 最終修正 | スクリプトの信頼確認と監査、スケジュールの表示と時計補正 | 完了 | `fix: tighten script trust wording and prompts, and harden schedules` |

### M6

| # | タスク | 状態 | コミット |
|---|---|---|---|
| 1 | 親子の規則と MCP の付与（デーモン） | 完了 | `feat(daemon): record sub-agent parents and attach the dgc MCP server` |
| 2 | `dgc mcp`（MCP サーバー） | 完了 | `feat(cli): serve sub-agent tools over MCP` |
| 3 | CLI と TUI での表示と有効化 | 完了 | `feat(cli): enable MCP per agent and show sub-agent trees` |
| 4 | M6 受け入れ | 完了（Codex の追加対応は Task 5） | `docs(orchestrator): complete M6 acceptance` |
| 5 | Codex の MCP elicitation を権限要求として中継 | 完了 | `feat(daemon): relay Codex MCP elicitations as permission requests`、`fix(daemon): require the dgc MCP server and prompt for its tools under Codex` |
| 最終修正 | 子の既定モード、モデル検証、Codex elicitation と MCP 内部エラーの応答 | 完了 | `fix: pin sub-agent modes and tighten MCP edges` |

## M7〜M10 の実装と受け入れ

| 項目 | 完了した範囲 | 確認した境界 |
|---|---|---|
| M7 日常運用と復旧 | [doctor](health.md)、単体と全候補の再開プレビュー | 停止後に直近の結果、未送信、保留、権限待ち、変更ファイル数を確認。診断で自動起動せず、プレビューで再送しない |
| M8 品質管理 | [turns、review status/note/resolve、runs compare](quality.md) | 同じ試行の報告、独立レビュー、検証結果と重複パス。古い指摘の登録拒否、再起動後の解決と再開、記録と送信の分離 |
| M9 協調作業 | [プロファイル、子の分離、依存 Run、統合 worktree](../../README.md#roles-dependencies-and-integration)、使用量と上限 | 自動承認の禁止、同一作業場所の拒否、上限到達、未コミット、競合、成功した複数ブランチの取り込み。元の作業場所は維持 |
| M10 継続運用 | [workflow](../../README.md#workflows)、[予定変更、履歴、次回時刻](schedules.md)、連続問題の通知、[容量と整理候補](health.md)、[SSH](../../README.md#ssh-access) | 依存ループ拒否、再起動後の重複防止、未信頼や変更後の検証拒否、確認待ち、予定の消費時刻と履歴の保持、切断時の自動起動防止 |

## M11〜M15 の実装と受け入れ

[実装計画](../superpowers/plans/2026-12-29-orchestrator-m11-m15.md)。CLI と daemon を一緒に更新し、新機能を使う前に daemon を再起動する。

| 項目 | 操作 | 確認した境界 |
|---|---|---|
| M11 | [capacity / runs blocked](../../README.md#parallel-runs) | 既存セッションで満枠、他プロジェクトの進行、上限0での再試行拒否 |
| M12 | [receipt show](../../README.md#recovering-a-lost-response) | 同時再送、応答消失、拒否と不明の区別、キュー取消後と再起動後の照会 |
| M13 | [runs integrations / verify](../../README.md#roles-dependencies-and-integration) | 終了0と7、期限後の継続、編集による失効、元エージェント削除後の参照 |
| M14 | [workflow](../../README.md#workflows) | 明示進行、手動確認後の表示、定義の誤った引継ぎを拒否、試行を指定した再試行、停止状態の復元 |
| M15 | [delivery watch / show](../../README.md#following-github-delivery) | 合成 gh 応答で同一 PR の base 不一致、再実行、キャンセル、指摘、整理候補を検証。実際の #227 のマージ後 SHA で成功6件と設定によるスキップ1件を照合 |

## 決定事項

- 公開はワークフロー定義だけから有効にしない。明示された GitHub 宛先・ジョブ・マージ権限を起動時に固定する。CI 修正は先頭の担当プロファイルで失敗 SHA から最大2回。データとして渡すのは指定ジョブ名で、外部のログやレビュー本文は自動転送しない。マージ条件は対象 PR の全必須ジョブと全体の成功、未解決のレビューなし、30秒以上離した2回の確認。リモート操作の応答が不明な場合は再照合する。マージ後の push CI は別途確認する。

- 開発サイクルは agent のみのグラフで明示的に有効化。信頼済みテスト名を起動設定に含め、担当ターン、スナップショット、検証結果、レビュー ID を再確認する。修正はタスクごとに最大2回。同一状態で同じ失敗が続く場合、配送結果不明、競合、統合検証失敗では停止する。権限回答とスクリプト信頼は自動化しない。統合はローカルの専用 worktree まで。通常のワークフローと前景の手動ゲートは維持する。

- G の前景での自動予約を daemon の明示的に承認された実行に変更。対象は非自動承認・非 MCP のエージェントステップ。従来の CLI の単発実行と確認ゲートは維持する。自動進行中と一時停止中のみ、既存の 0600 の workflow レコードにプロンプト、設定との対応、予約 ID を保存。確認済みの Reserved だけを復旧し、起動済みまたは不確定のターンは再送しない。権限待ちは利用者に委ねる。失敗・競合・停止・完了時は自動進行を解除し、追加のプロンプトを削除する。新規依存なし。

- G で作成するのはエージェントタスクのグラフ。実行を確認したときに、全プロンプトを含む定義を利用者指定の新規ローカルファイルに 0600 で保存する。既存ファイルへの上書きとシンボリックリンク経由の作成は拒否。CLI と同じ定義検証と daemon の実行条件を使う。G の進捗画面を開いて明示的に実行した間だけ後続予約を自動化。画面を離れた場合、切断、確認待ちや失敗時には自動進行を止め、送信済みの Run は維持する。再開には元定義の確認が必要。権限・チェック・手動ゲートは既存の手順で扱う。

- TUI の workflow 操作は、ローカルの元 TOML と必要なら元の --prompt を入力して CLI と同じダイジェストを検査する。未起動ステップのプロンプトは新たに保存しない。表示更新と起動・検証・後続予約を分離し、各操作で対象を明示して確認する。CLI の --resolve は従来どおり自動進行。権限ダイアログの規則とスクリプトの信頼境界は変更なし。

- workflow の競合検査は Git の一時オブジェクトを使い、元の ref と作業ツリーを更新しない。明示した --resolve の前景処理に限り、解決用 worktree 内の競合パスだけを一時 index に取り込み、信頼済みチェックと同一のスナップショットを再確認する。競合マーカーを含む作業コミットは後続履歴に含めない。権限の承認やスクリプトの信頼は自動化しない。

- M25 Git 用の一時 index をモード 0700 の固有ディレクトリで扱い、時間切れも含めてスコープ終了時に破棄するため、daemon で既存の tempfile を通常依存へ変更。未コミット内容の記録は dev --checkpoints を選んだ時のみ。ブランチと stash は動かさず、復元時だけ新規 worktree を作成。オブジェクトは Git の GC 対象。会話分岐は選択ターンの入力と成功回答を新セッションへ渡す。

- M16〜M18 個別レビュー。Git 管理外の dgc.json も検証の対象に含め、起動時と同じ内容を信頼している場合だけ結果を有効とする。失敗した元試行への追加指示は、その権限待ちや停止を優先して追跡する。元試行の失敗を取り消すには再試行が必要。

- M16〜M18 最終レビュー。対象側の latest-review.json に最新レビュアーとそのターンを保存。削除済み・旧版で照合不能なレビューは新規依頼が必要。4096 バイト以内の完結した JSON オブジェクトのみ判定する。手動 resume の待機と自動停止中の待機を区別。

- M18 protocol 13。途中報告は最終回答と別の Progress。秘密入力を拒否し、質問は既存の全行閲覧・全問回答ルールを維持。未追跡ファイルの本文は明示選択時だけ同じ FD でハッシュした 24 KiB 以下のテキストを表示。古いレビューの件数省略と読取失敗を区別。

- M17 既存の Run に必須検証と起動設定を保存。既定は Codex、専用 worktree、必須 check。既存会話からはクリーンな HEAD を新しい会話に引き継ぐ。

- M16 履歴の元試行を維持。レビューはプロンプトで JSON を要求し daemon で検証、自由文は要確認。登録と解決は明示操作。PR は単独 HEAD または検証済み統合 HEAD と照合。

- 2026-12-29。M15 は CLI 側の gh のみが GitHub を読み取る。既存 tokio の process と io-util を CLI に明示し、応答サイズと実行時間を制限。レビューの投稿や修正実行は行わない。

- 2026-12-29 M7〜M10。ユーザー指定の範囲はチャットの開発ロードマップ。以下は実装上の選択。既存プロトコル11に追加 RPC と省略可能フィールドを追加。新規操作は予定時刻の読み取り以外ユーザー専用。MCP の作成権限は拡大しない。別 worktree の子も親子関係による操作の対象になる。
  - Run は予約時にプロファイルを解決して固定。依存先の検証では成功した最新試行の終了を確認し、登録済みのクリーンな worktree のコミットだけを利用。git merge-tree と commit-tree は既存の登録済み子プロセス経路を使う。統合先は新規ブランチ限定。自動 push はしない。
  - workflow は CLI の明示的な1回の進行とし、同じ依頼 ID で再実行。定義の読み込みと照合には workspace 既存の toml、serde、sha2 を CLI からも使用。定義・入力・解決したプロファイルの変更は拒否。スクリプト起動は明示オプションかつ既存の信頼判定を通す。確認ステップはその呼び出し限り。プロバイダー要求には回答しない。
  - 既存の libc を CLI 通常依存に移し、転送ソケットと親ディレクトリの所有 UID を実効 UID と照合。転送先では自動起動しない。本人確認は SSH のホスト鍵検証とアカウント認証に依存する。ネットワーク待受は追加しない。
  - ターン履歴は直近24件、各観測に750ms上限。割り込み時は終了時点が欠け得る。保存された使用量だけを集計し、容量管理は整理候補の提示まで。削除には既存の明示的な purge と安全検査を使う。

- 2026-12-29 保留を含むキューは v2。v1 の読み手が追加フィールドを無視して未確認の指示を送信することを防ぐ。通常キューと解放後は v1 を維持。単一ターンの独立レビューは Run の枠を使用しない別会話とし、元の未コミット変更も読める同じ worktree で起動する。Codex は read-only、Claude は plan。作業ツリーの隔離はなく、利用者が許可を判断する。検証の一覧は同じターンで最大32スクリプトの直近実行で、最新1件の判定を従来のフィールドに残す。

- 2026-12-29 監督改善の通信変更にプロトコル11を使用。差分は各区分8 MiBまで全体を取得して照合し、24 KiBずつ返す。省略時に操作不可とする条件、未追跡の内容上限、既存の完全なハッシュ計算を維持。ページ間の履歴は保存せず再取得する。

- 2026-12-28 定時実行の重複防止。履歴は直近20件に限られ、手動実行も含み、強制終了時には結果が残らない。スケジュール記録に `timing.consumed_through` を追加し、時計の後退時もこの時刻以前の予定を選ばない。旧形式は保存された次回時刻を最も早い候補とし、履歴で定時実行と判別できる時刻以前も除く。旧形式で予定時刻と実行時刻が秒まで一致する履歴は手動と区別できない。

- 2026-12-27 初回とキューに加え、idle 送信・中断後の置換・レビュー送信も送信前に入力とターン ID を記録する。M1 の送信エラー処理を更新し、通常の追加送信で明示的に拒否された場合は失敗を記録して idle に戻す。通信断や矛盾した応答は結果不明でセッションを止める。Codex の RPC エラーはメソッドと数値コードに絞り、既知の必須 MCP 起動失敗のみ定型文を添える。プロトコルと保存形式は維持。

- 2026-12-26 キュー先頭を送信する前に入力とターン開始を記録し、残りを従来の `queue.json` 形式で保存する。明示的な拒否、書き込み前に判明したプロバイダー終了・入力 ID 不一致では先頭を戻す。復元の保存に失敗してもターンの失敗は保持する。送信中のタイムアウトや通信断、送信後の終了で応答を失った場合は、受理を判定できないので結果不明で止め、再開時にその入力を再送しない。中断後の空キューの保存に失敗した場合は破棄イベントを出さず、キュー確認を案内する。

- 2026-12-26 第2〜5段階。Codex の使用量は差分を確定できない場合に推定しない。wait は成功と idle を区別する新しいコマンドとし、既存の run --follow の意味を変えない。Run 入力の保管量は削除なしで確認可能。依頼 ID の再利用防止が必要なため、台帳の自動削除は行わない。
- 2026-12-26 第5段階。停止とアーカイブのプレビューは旧 daemon に追加フラグを無視されないよう、専用の利用者限定 RPC を採用。--into は比較だけに使い、削除条件は記録済み base を維持。再開候補は停止・失敗一覧であり、再開可能性の保証はしない。一括の自動再開はしない。

- 2026-12-26 第1段階。ユーザー指定によりセッション許可のない要求では TUI の s を表示・受理せず、CLI の --session は理由付きで拒否。許可可能な要求だけ session_scope を送る。ソケットプロトコル10へ更新、再起動が必要。Claude 中断時に未開始かつ対応するキュー証拠・結果のない場合は置換を送らず要確認で停止する。旧結果の混入と自動再送を防ぐため。明示された入力 ID の不一致や結合、ゼロターン成功、実行保留も成功としない。実機での UUID 返却・中断順は未検証。

- 2026-12-16 PR 6。通常再開は idle でも生存枠を使い、レビュー再開は 1 ターンで停止。どちらも満枠時は拒否。再試行は予約後に空きを待てる。元の試行結果は保持し、再開ごとに task と起動証跡に同一の ResumeId を保存する。停止を裏付ける証跡が欠ける場合は枠を維持し、自動再送しない。旧台帳では省略可能な項目とし、RPC 形式は維持。

- 2026-12-16 PR 5。起動 API のエラーだけでは子の未生成を確定できない。Run の provider に限り exec 直前に PID を内部パイプへ通知し、agent の 0600 の `run-process.json` に agent / attempt / turn ID と対応づけて保存する。未起動が確定した場合か、PID と同番号のプロセスグループが両方とも存在しないと確認できた場合だけ停止確認を記録。旧版の証跡なし、読取失敗、ID 不一致、PID 再利用、照会不能は枠を維持。手動の強制解放や自動再送は追加しない。

- 2026-12-16 PR 4。利用者指定により、指摘は元セッションで別ターンとして一括送信し、検証は明示指定した信頼済み dgc.json のスクリプトに限る。最新の検証を agent ごとの 0600 ファイルに保持。環境変数は収集せず OS、アーキテクチャ、シェル、作業場所を記録。開始・終了・表示時の差分が一致し、終了値 0 を確認できた場合だけ合格。差分実体と未追跡内容をプロセス再起動後にも照合するため daemon に sha2 0.10.9 を追加。標準の std 機能でファイルを逐次ハッシュし、未追跡内容を RPC に載せない。照合不能なら操作を無効にする。

設計書から外れた判断、追加依存とその理由を日付付きで追記する。

- 2026-12-16 PR 3。利用者の指定により再試行は停止を確認し、元の worktree がクリーンな場合だけ再利用する。予約前と実行直前に再確認し、新しい試行に別 agent / turn を割り当てる。タスクは独立したものだけ。起動待ちは再起動で中断し、起動済みで成否不明の試行は要確認。起動枠は daemon 全体で 2、設定 `run_concurrency = 1` で縮小する。プロトコル 9 に利用者専用 RPC を追加。CLI は 1〜32 件、TUI の新規入力は 2 件。Run の root に dgc MCP は付けず、Claude manual / Codex workspace-write を明示する。

- 2026-12-16 PR 2。ソケットプロトコル 9 でイベントに `turn_id` と終了時の `outcome` を追加。更新時は `dgc daemon stop` で旧 daemon を停止する。予約時は型付き入力で省略時の既定値とラベル順を正規化し、タスク順とプロンプトの空白は保持。予約の戻り値は RunId。処理中に落ちた試行は要確認にし、turn の終了とプロセスの停止確認を分ける。エージェントの purge では入力を含む台帳を削除しない。

- 2026-12-16 PR 1。ソケットプロトコル 8 では `permission.list` を最大 128 件・エンコード後 256 KiB の概要に限定し、`permission.get` に詳細を分離。更新後に `dgc daemon stop` が必要。ユーザーの選択により CLI は明示的な `allow` / `answer` の直前に詳細を再取得し、事前の `show` は必須にしない。TUI は端末内の BEL のみを ID ごとに一度出す。詳細取得中・失敗時は Esc まで決裁キーを受けず、再接続後は一覧の再取得と操作待ち時間の経過を待つ。

- 2026-12-15（WP3、独立レビューの I1 への対応。統括者が決定）: 表示中の権限要求が他所で解消された場合は、ダイアログを `This request was resolved elsewhere — press Esc` の通知に置き換える。通知中は Esc 以外のキーと貼り付けをすべて受け流し、次の要求は自動で開かない。Esc でツリーに戻り、次の要求には通常の空入力と arming の規則を適用する。このダイアログの理由欄から送信した拒否が成功した場合も、同じ入力制御で `Denial sent — press Esc` を表示する（再レビュー m1、統括者が決定）。`a`、`d`、質問への Enter で送信した応答が成功した場合は通知を出さない。応答を待つダイアログで送信が失敗し、要求がすでに消えている場合も、他所で解消された旨の通知を表示する（最終確認 m1、統括者が決定）。要求が保留中ならエラーを表示し、同じダイアログで再試行できる。
- 2026-12-15（WP3、Task 1 の記録から決定）: `ExitPlanMode` の本文は各要求の `input.plan` から取り、`Edit` 後の再提出もその要求の本文を表示する。`planFilePath` は escape して本文の前に 1 行で表示する。本文がないか文字列でない場合は `body: None` とし、`Claude sent no plan text` を表示して承認・拒否を受け付ける。本文は 64 KiB を上限に UTF-8 の文字境界で切り、画面に切り詰めを示す。複数選択は配列で返し、自由入力があれば末尾に加える。拒否の理由はそのまま渡し、省略時は既存の固定文を使う。Claude の `manual` 起動時は wire で報告される `default` と照合する。
- 2026-12-15（WP3、ユーザーの選択）: Claude の `AskUserQuestion` には TUI の権限ダイアログで回答する。数字キーで選び、複数選択は数字キーで選択肢に移って Space で切り替える。`o` で「その他」の 1 行入力を開く。Enter で送信し、送信できるのは全問に回答済みで、arming が済み、質問を最後まで読んだ（`seen_end`）ときだけ。質問では `a`/`s` を使わず、`d` は拒否。入力欄を閉じると arming をやり直す。理由の入力欄からは Enter で拒否だけを送る。どちらの欄も貼り付けは 1 行にし、Esc は編集中の変更を破棄する。AGENTS.md の「TUI permission safety」に反映した。
- 2026-12-15（WP1 の持ち越し、ユーザーの選択）: `--mode` もプロファイルのモードもない Claude の起動と再開では、`--permission-mode manual` を渡す。リポジトリやユーザー設定の `defaultMode` は dgc 経由では適用しない。allow ルールは従来どおり Claude が適用する。
- 2026-12-14（WP2、再レビューの R1）: 状態ルートの現在・繰越記録にある cgroup だけを、移動・回収・接続分類の対象にする。移動先は最も外側にある記録済み cgroup の直接の親。未記録の世代 cgroup は越えず、デーモンと新しい世代 cgroup をその配下に置く。名前は `dgc-` と小文字16進32桁が一致するときだけ世代 cgroup として扱う。
- 2026-12-14（WP2、再レビューの R5・N9）: macOS のブート照合は `kern.bootsessionuuid` を使い、取得できない場合や旧時刻形式では PID と開始時刻で照合する。macOS 実機では未検証。Linux で凍結された混在グループは確認済み同一 UID の PID に凍結中の SIGKILL を送ってから解除する。凍結確認に失敗した混在グループは引き継ぐ。

- 2026-12-14（WP2、独立レビュー）: Linux の一括停止は、cgroup を凍結して全 PID の実 UID・実効 UID がデーモンと一致した場合に限る。異なる資格情報または未確認のプロセスは保持し、件数を警告する。個別停止の対象は同じ UID と開始時刻を確認したプロセスに限る。
- 2026-12-14（WP2、独立レビュー）: 起動時の停止予算を使い切っても起動を中止しない。警告し、確認済みの生存プロセスは再開ガードに残す。回収できない cgroup はリストで次世代へ引き継ぎ、空になったときに削除する。自身を囲む cgroup からの移動に失敗した場合は `process groups (nested)` とし、接続を監督下として扱う。包囲 cgroup の扱いは再レビューの R1 で更新した。

- 2026-12-13（WP2、実装）: 「cgroup＋記録で段階的」を適用した。ソケットプロトコル 6 は継続し、`daemon.status` への応答項目を追加した。回収済みのリーダーと PGID の同一性を証明できない場合は終了させない。確認済みの生存プロバイダの記録は再起動をまたいで保持する。リンクは拒否する。cgroup の引き継ぎと停止予算の扱いは独立レビューで更新した。

- 2026-12-13（WP2、ユーザーの選択）: 異常終了後の生存プロセスは段階的に収容する。Linux で子 cgroup を作れる場合は、監督下の子を世代ごとの cgroup に入れ、起動時に前世代を `cgroup.kill` で止め、その cgroup からの接続を監督下として扱う。作れない環境と macOS では、0600 の世代記録（pid、開始時刻、pgid）で前世代のプロセスグループを止め、警告を出す。systemd には依存しない。どの方式でも、監督下の環境からの自動起動を拒否し、自動起動するデーモンは `/` に移ってリポジトリ固有の環境変数を引き継がない。旧世代のプロバイダが生存中のエージェントは resume しない。
- 2026-12-12（WP5 レビュー、起動と一覧）: 時計が最新の作成時刻より遅い場合は補完と保持処理を次回へ送る。接続を受け付けながら補完と初回保持処理を実行する。一覧はカーソルより後のファイル名を並べ、ページに必要な記録だけを開く。子孫判定は保存済みの親 ID を使う。クライアントは同値・降順カーソルを拒否する。

- 2026-12-12（WP5 レビュー、スケジュール）: 新規エージェント用スケジュールに `archive_when_done`（既定 false）を保存する。成功して idle から停止したときだけ、同じ排他内で通常のアーカイブ処理を行う。失敗・中断は調査用に残す。

- 2026-12-12（WP5 レビュー、purge）: 作成世代を照合して候補と子孫を排他の外で調べる。対象ごとに状態を `.purging-<ID>-<UUID>` に退避して記録を消し、再帰削除は排他の外で行う。権限中継などの待ちを避けるため。起動時は中断した操作を安全条件の確認後に完了する。応答は 768 KiB に収め、全件数と省略の有無を返す。

- 2026-12-13（WP5、macOS CI）: 退避と記録削除の順序を維持し、同期は最大 256 件の組ごとに退避後と記録削除後の 2 回にまとめる。両段階の更新は対象ごとの排他、同期と再帰削除は排他外。退避中の ID は別の purge からスキップし、履歴取得は空を返す。最初の同期失敗時は組の記録を削除せず、退避を次回起動時の回復に残す。

- 2026-12-12（WP1 のモード遷移）: `permission_mode_changed`（`mode`、`auto_approve`）を追加し、ソケットプロトコルを 4 から 5 に上げた。初回の `system/init` は起動指定との差異、自動承認、再開のいずれかで記録する。以後は変化を記録する。未知の文字列は `unknown` にまとめ、自動承認と同じ警告を CLI と TUI の履歴に表示する。
- 2026-12-12（不足機能の調査と WP1 の方式）: ユーザーは[実装計画](../superpowers/plans/2026-12-12-orchestrator-gap-roadmap.md)の推奨順（WP1 → WP5 → WP2）を選び、計画書は最初の実装 PR に含める。WP1 の方式は A を選んだ。Claude は常に `--settings '{"useAutoModeDuringPlan":false}'` 付きで起動する。`plan` は自動承認モードに加えない。Claude Code 2.1.346 の haiku で、明示した plan と `EnterPlanMode` 経由の plan の両方で `false` により Bash が `can_use_tool` になることを確認した。plan で `.claude/settings.local.json` に `{"useAutoModeDuringPlan":false}` を置き、フラグを省略しても Bash の要求が届いた。ローカル設定を `true` にして `--settings '{"useAutoModeDuringPlan":false}'` を付けた場合も届いた。再確認 2 回の記録は fixture に含めていない。公式資料では、ユーザー・ローカル・管理設定の有効な設定元のいずれか、または `--settings` の `false` で分類器の審査が止まる。[Claude Code の設定リファレンス](https://code.claude.com/docs/en/settings-reference#useautomodeduringplan)
- 2026-12-07（ソケット認可の導入とレビュー対応）: 接続受理時のプロセス系譜と保存済みの親 ID で認可する。子孫への状態変更は、呼び出し元が MCP 有効かつ未アーカイブの場合に限る。拒否は既存の形式で `FORBIDDEN`（`-32011`）を返せるため、プロトコル版は 4 のまま。アップグレード時はデーモンを再起動して認可を有効にする。履歴取得と購読の補完は読み取り専用にし、信頼ディレクトリを準備する `script.list` はユーザー接続に限る。
- 2026-12-07（停止時の孤児回収）: Linux の正常停止では、プロバイダーとスクリプトの停止後に登録外の子を終了・回収し、引き取った子孫を再走査する。独自セッションのリーダーでは、登録済みの子がいないグループも終了対象にする。回収は時間と回数で制限する。SIGKILL、OOM、クラッシュ後に生存した子孫はデーモンの外へ引き取られ、次のデーモンにユーザーとして分類されうる。起動時の永続的な回収は cgroup または systemd scope で管理する案を追跡する。[改善候補 高 3](improvements.md#daemon-abnormal-exit)
- 2026-12-07（プロセスの識別と回収）: Linux の専用デーモンだけを subreaper にし、生成・登録と回収をプロセス共通のロックで調整する。回収器は `/proc` を分割して調べ、管理する待機ハンドルがない孤児を PID 指定で回収する。Linux では `SO_PEERPIDFD` を優先し、利用できない場合は受理と同じ tick 以前に起動して再照合時にも生存するピアを分類する。後者では受理までの待ち時間と tick の丸めの間に PID が再利用されると誤認しうる。macOS は `LOCAL_PEERPID` と `proc_pidinfo` を使うベストエフォートの系譜確認で、他の Unix は UID で照合する。固定済みの `libc` と Tokio で実装した。[Linux の subreaper](https://man7.org/linux/man-pages/man2/PR_SET_CHILD_SUBREAPER.2const.html) [proc_pid_stat(5)](https://man7.org/linux/man-pages/man5/proc_pid_stat.5.html)

- 2026-12-07（ソケット認可の停止処理、再レビュー対応）: 停止の期限内に応答しない actor は中止して完了を最大 2 秒待つ。provider セッションの破棄でプロセスグループが終了し、別セッションの子孫がデーモンに引き取られてから孤児回収に入る。停止時に中止した actor は `failed` ではなく `stopped` として記録する。subreaper 有効化時点の直接の子（PID と開始時刻）は dgc が起動していないため終了させない。`EPERM` で終了できない子孫は一度だけ件数を警告して回収を続ける。前面の `dgc daemon run` は SIGHUP も正常停止として扱う。範囲付き操作は呼び出し元が `stopped`、`failed`、`archived` のいずれでもない場合に限る。`dgc daemon stop` の待機は、デーモン側の停止上限（`SHUTDOWN_BOUND`、スクリプトの出力回収 1 秒を含む 18.5 秒）を共有する。起動中のエージェントを待つスケジュール実行には上限がなく、README に例外として記載した。`nohup` で SIGHUP が無視されている場合は無視を維持する。孤児回収は、中止した provider がまだ生存している間は走査を続け、グループ終了後に付け替わる子孫を取りこぼさない。Codex への委譲は実装途中で「cybersecurity risk」として打ち切られたため、Codex が先に書いたテストに合わせて実装を直接行った。
- 2026-12-02（ユーザー決定、ソケット認可）: Codex の `workspace-write` からソケットに接続できることを観測し、同一 UID 内も一律に同等とする設計 §9 の当初方針を変更した。監督下のエージェントに許可するのは読み取り RPC と MCP 相当の子孫操作。macOS はベストエフォートとする。[設計 §9](../superpowers/specs/2026-11-25-orchestrator-design.md#9-セキュリティ要件受け入れ条件)
- 2026-12-02（wire 再記録のレビュー対応）: Claude の各 `user` に UUID v4 を付け、`still_queued` の一致する UUID を特定の旧入力が残っている証拠として扱う。入力 UUID の生成・照合に、既存のワークスペース依存 `uuid`（`v4` のみ）を dgc-daemon に追加した。空配列でも全体 20 秒以内かつ応答後最長 1 秒、旧結果を待つ。明示的な空配列で旧結果が来なければ、次の入力を送った後の最初の `system/init` を置換の開始と推定する。フィールド省略や非空配列からの UUID の欠落では、この推定を有効にしない。
- 2026-12-02（Part 2 の記述訂正）: Claude 2.1.334 の UUID 付きの開始前中断で、`still_queued: []` の後に旧 `init` と `aborted_streaming` の結果を観測した。`system/init` の能力名 `interrupt_cancel_queued_v1` と `interrupt_requeue_taken_v1` も踏まえると、空配列はキュー内で取り消されて出力しない入力と、CLI がすでに取り出して中断結果を出す入力の両方に整合する。これは CLI の内部動作についての仮説。猶予後の旧 `init` を正確に区別する候補として、`--replay-user-messages` で同じ UUID が `system/init` より前に返り、単なる受領とターンの開始を見分けられるかを確認する。2.1.334 の中断での順序は未検証。[Claude Agent SDK の実装](https://github.com/anthropics/claude-agent-sdk-python/blob/main/src/claude_agent_sdk/client.py)

- 2026-12-02（実プロバイダの wire 再記録）: Claude 2.1.334 の開始前中断で UUID なしの入力には `still_queued: []`、UUID 付きの入力には対象の UUID が返った。どちらも中断要求から 57 ms 以内に旧 `result` が届き、次の `system/init` より先だった。当時は送信形式を維持し、上記レビュー対応で UUID 付きに切り替えた。`--include-partial-messages` での試行では中断応答 → 旧 `assistant` の text 行 → 旧 `result` の順を実機で確認した。
- 2026-12-02（実プロバイダの wire 再記録）: Codex 0.173.0 で `excludeTurns: true` と明示のポリシー・サンドボックスを指定して再開後、同じ thread ID のターンで会話文脈を取得できた。コマンドの承認一覧には `decline` がなく、ファイル変更は一覧の省略時に `decline` を受理した。中断応答後から完了までに item の delta / 完了通知は観測しなかった。現行の承認・再開・中断処理で対応できる。

- 2026-12-02（M1 Task 14 の再レビュー対応）: 当時の dgc は `user` に UUID を付けていなかった。CLI が `still_queued: []` を返しても旧入力が残る可能性があるため、中断全体の 20 秒以内かつ応答後最長 1 秒、旧結果を待つようにした。UUID 送信後にも空配列の曖昧さが残ることは上記の Part 2 で確認した。[Claude Agent SDK の変更履歴](https://github.com/anthropics/claude-agent-sdk-typescript/blob/main/CHANGELOG.md#03205)

- 2026-12-02（M1 Task 14 のレビュー対応）
  - Codex は自然完了の適用時に世代を付け、イベントチャネルの枠を確保してから共有ロック下で発行可否を照合する。idle-skip は同じロックで未発行の完了を失効させる。すでにチャネルにある完了は actor が状態を変えず記録する。Claude も idle-skip の世代更新を維持する。セッションのラッパーは `drain_interrupt_events` を転送する。
  - Claude の応答後に reader の待ち行列が上限を超えたら、その時点で `result` 待機を打ち切る。受理済みの出力を順番どおりに記録し、以後の旧出力は破棄件数だけを記録する。制御応答前の上限超過では既存の終了処理を使う。
  - Claude の連続中断では、今回のターンに新しい期限を設定する。先行ターンの `result` が残っていれば、それを受け取るか、今回のターンの `system/init` を識別するまでは先行ターンの出力を引き続き破棄する。旧ターンと今回のターンの境界を識別できる場合に今回の出力を受理する。
  - 未開始かつ空の receipt で待機を省く判断は、上記の再レビューで撤回した。
  - 未確認の順序は上の実機確認待ちに記録した。フィールド省略時や非空配列から UUID が欠落した場合の待ち続けと、空配列の後で猶予を過ぎた旧 `system/init` の誤帰属を区別する。

- 2026-12-02（M1 Task 14）: Claude の中断全体の 20 秒の期限内で、成功応答から最長 1 秒、旧ターンの `result` を待つ。応答後の待機にも reader の 2,048 件の上限を適用する。満杯のチャネルへの発行完了を待つと actor と相互待ちになるため、発行と同じロックの下でチャネルと待ち行列を順に取り出す。actor は新しい `drain_interrupt_events` の結果を `Idle` や次の入力より先に記録する。他のアダプタはチャネルのスナップショットを使う。
  期限までに受理した出力は履歴に残す。期限後は旧ターンを追跡している間の出力を破棄し、デバッグログには件数だけを出す。履歴用のイベントを増やすだけでは wire 上の入力と出力を対応付けられない。破棄は旧 `result`、または置換開始と推定した `system/init` で終える。未開始の場合、明示的な空配列のときだけ、待機後に次の入力を送ってから最初に届く `system/init` で置換開始を推定する。旧 `init` が猶予後に届けばこの推定は外れうる。合成テストでは、空配列で旧結果が来ない場合と、UUID が列挙され旧結果が届く場合を確認した。
  Codex 0.172.0 の記録では `turn/interrupt` の成功応答以降に中断対象の delta と `item/completed` がなく、既存実装は応答時に受信済みの部分テキストを発行し、`turn/completed` までの後続通知を `turnId` で抑制する。応答後の処理はこの方式を維持し、別経路である自然完了と idle-skip の競合はレビュー対応で修正した。

- 2026-12-02（優先度 3 の診断・開発時の検査、レビュー対応後）
  - `DGC_STATE_ROOT` の相対パスは MCP 添付と同じ `std::path::absolute` で解決し、ソケットの絶対パスをバイト数で検査する。100 バイトを超える場合は接続や起動の前に設定名と上限を返す。MCP ツールの `daemon_paths` は `StateRootSocketPathTooLong` の場合だけ、設定名とパスの長さ・上限を `message` で伝える。パス文字列は含めない。その他のパス解決失敗では `kind` だけを返す。
  - CLI の stdout 書き込みで `BrokenPipe` を受けたら、通常は追加の診断を出さず終了コード 0 とする。テキストと JSON に適用する。`--follow` は次の書き込みで切断を検出し、その終了コードはエージェントの成否を表さない。`script trust` のプレビュー中に切断した場合は、信頼を記録せず終了コード 1 を返す。stderr への診断は書き込みに失敗しても終了コードに影響しない。デーモン・MCP・TUI は既存の SIGPIPE 設定と I/O エラー処理を使う。
  - `--version` の不安定テストで `ETXTBSY` を再現した。別の子プロセスがテストの書き込み FD を fork で継承できるため、シェルのフィクスチャは書き込み専用の子プロセスで生成し、その終了を待ってから実行可能にする。デーモンは既存のプロバイダー実行ファイルを読み取り・実行するため、この競合の修正はフィクスチャの生成に限る。
  - workspace archive 後は、同じプロジェクトの worktree が共有する空の親を保持する。削除する利点は小さく、残しておけば外部の `git worktree add` などがモード 0700 以外で親を作り直す機会を避けられる。デーモンごとにマネージャーは 1 つで、`InstanceLock` により状態ディレクトリを同時に使うデーモンも 1 つに限られる。親はストアごとのプロジェクト ID を含む名前で分かれる。create と archive は `write_lock` で直列化されるため、将来削除が必要になれば、同じロックの下で空の親に `fs::remove_dir` を使え、dgc 内の作成とは競合しない。

- 2026-12-02（優先度 2 の並行操作、レビュー対応後）: ロックの取得順はスケジュール実行、対象ワークスペースのエージェント起動、スクリプト開始。workspace archive は同じワークスペースの進行中の起動を待ってからエージェントを一覧し、ワークスペースの保存までその起動を排他する。保存後の create、resume、handoff は `INVALID_STATE`（`workspace_archived`）を返す。スケジュール起動とアーカイブの排他はディスパッチャーのスケジュール実行ロックが担う。
  起動ロックをワークスペース単位にし、別ワークスペースのアーカイブ待ちで MCP の `create_agent` が 15 秒で `daemon_timeout` を返し、再試行で子エージェントが重複する経路を解消した。同じワークスペースで 15 秒を超えるアーカイブが失敗すると、タイムアウト済みの `create_agent` がロック解放後に起動を進めることがあり、再試行で重複しうる。最後の利用者が離れたらロックの登録を解放する。handoff はログと Git を先に読み、実際の起動時だけ共有ロックを取得して状態を再確認する。`--dry-run` は起動ロックを取得しない。
  スケジュールの tick、run、remove は既存のエントリ単位のロックで直列化する。get/list は、そのロックの下で公開したメモリ上の状態を使う。プロバイダーが起動を受理した後に保存が失敗しても、get/list はその実行を表示する。
  `dgc mcp` は `wait_agent` 1 件につきデーモン接続を 2 本保持するため、プロセスごとの `tools/call` を 16 件に制限する。超過要求は `-32000` を即時に返し、終了済みタスクと取消処理済みタスクの枠を再利用する。

- 2026-12-02（actor 終了時の後始末）: create と resume の actor を監督し、終了時にコマンドチャネルが同じ live 登録を残している場合に限って、保留権限を取り消して `Failed` とする。デーモンの panic フックは固定文言と発生箇所だけを表示する。
  プロバイダーにユーザーの判断を書き込んだ直後、actor が解決を記録する前に panic した場合、履歴には `cancelled` が残る。取消は履歴上の記録で、プロバイダーのプロセスグループは終了し、追加の承認は送られない。
  再起動時は `Running`、`WaitingPermission`、`Idle` のログを最新の `TurnStarted` または両世代で合計 768 KiB まで末尾から読み、未回答の取消を記録してから `Stopped` を保存する。`Idle` は要求の記録後、`WaitingPermission` の保存前に終了した場合を含む。`Starting` は権限の走査を省いて `Stopped` を保存する。

- 2026-12-02（M1 Task 11 の保留指摘への裁定、PR #192 の CI 失敗とレビューを受けて更新）: Claude の中断成功時は、アイドル判定と制御応答の両経路で未発行の完了・権限通知を失効させる。発行との順序は共有状態のロックで確定する。actor が受け取った権限通知は既存の保留マップと照合する。中断全体に 20 秒の共通期限を設け、制御エラーは固定文面で返す。通常時は reader の待ち行列が `EVENT_BACKLOG_LIMIT`（1,024 件）に達すると、actor がイベントを受け取るまで次の行を読まない。初期化と中断では期限内かつ `CONTROL_WAIT_BACKLOG_LIMIT`（2,048 件）まで読み進める。中断は最初の権限拒否前に読み取りを再開し、通常時に 1 行で上限をまたいだ分も含めて保留件数を数える。応答処理後は通常の制御に戻る。制御待ちの上限を超えた場合はプロセスグループを終了し、受理済みのイベントを受信順に送ってから固定診断付きの `Exited` を 1 件発行する。

- 2026-12-02（M1 Task 12 の保留指摘への裁定）: Codex の中断中に対象ターンの `turn/completed` が届き、その後に `-32600` 以外のエラーが返った場合は、通常の完了イベントを届けて中断を成功として扱う。完了が未着なら中断中の抑制を解除し、プロバイダのエラーコードを本文抜きで返す。actor は回答済みの承認を `cancelled` として取り消し、固定の `interrupt_failed` を記録する。キューは保持し、ターン完了時に次の入力を送る。後続の承認は通常どおり提示する。成功応答と `-32600` には従来の中断処理を適用する。

- 2026-12-02（Codex 中断失敗のレビュー対応）: actor はバッファから承認通知を受け取った時点で照合する。Codex は、中断での取消やターン終了で項目を取り除く既存の保留承認マップを使う。取消 ID の履歴は追加せず、エラー後に届く新規承認は通常どおり提示する。

- 2026-11-27 (M6 最終レビュー裁定): プロファイル解決後もモード未指定の子は、スケジュールと共通の既定値（Claude `manual`、Codex `workspace-write`）を起動と保存に使う。モード未指定のルートは従来の起動経路を使う。`agent.create` のモデルは先頭 `-` と UTF-8 で 256 バイトを超す値を `INVALID_PARAMS` で拒否する。2026-11-27 参照。[Claude Code の権限モード](https://code.claude.com/docs/en/permissions#permission-modes) [Codex 設定リファレンス](https://learn.chatgpt.com/docs/config-file/config-reference)
- 2026-11-27 (M6 最終レビュー裁定): Codex は有効なターンに結び付かない MCP elicitation に `cancel` を返し、フォームの `decline` と同じ固定文面の `Error` を記録する。MCP のツールタスクがパニックした場合は Tokio のタスク ID から対応するリクエスト ID を取得し、固定文面で JSON-RPC `-32603` を返す。2026-11-27 参照。[Codex App Server](https://learn.chatgpt.com/docs/app-server#mcp-server-elicitation-requests) [Tokio JoinSet](https://docs.rs/tokio/1.53.3/tokio/task/struct.JoinSet.html#method.join_next_with_id) [JSON-RPC 2.0](https://www.jsonrpc.org/specification#error_object)

- 2026-11-27 (M6 Task 5 レビュー裁定): Codex の MCP 有効時は、起動引数に `-c mcp_servers.dgc.required=true` を加える。サーバーの起動失敗は `thread/start` または再開の失敗になる。ユーザー承認モードでは `-c mcp_servers.dgc.default_tools_approval_mode="prompt"` も加え、ツールごとに許可を求める。`full-access` の承認ポリシーは `never` のため、都度承認の追加はユーザー承認モードに限る。両設定の適用範囲は起動した Codex プロセス。2026-11-27 参照。[Codex 設定リファレンス](https://learn.chatgpt.com/docs/config-file/config-reference) [Codex App Server](https://learn.chatgpt.com/docs/app-server#mcp-servers) [Codex 0.172.0 の承認処理](https://github.com/openai/codex/blob/rust-v0.172.0/codex-rs/core/src/mcp_tool_call.rs#L1919-L1933)

- 2026-11-27 (M6 Task 5): Codex CLI 0.172.0 の `codex app-server generate-json-schema` で `McpServerElicitationRequestParams` と `McpServerElicitationRequestResponse` を確認した。要求は `threadId`、`serverName` とフォーム（`form`、`openai/form`、`openaiForm`）または `url` を持つ。`turnId` は省略または null にできる。応答は `action` に `accept`、`decline`、`cancel` のいずれかを指定し、入力を送らない場合は `content: null`。2026-11-27 参照。[Codex App Server の MCP elicitation](https://learn.chatgpt.com/docs/app-server#mcp-server-elicitation-requests)
- 2026-11-27 (M6 Task 5): 公式の Codex 0.172.0 は、通常フォームに空のオブジェクトスキーマと `_meta.codex_approval_kind = "mcp_tool_call"` を付けてツール承認を識別する。`serverName`、`_meta.tool_name`、任意の `_meta.tool_params` を要約に使用する。入力を求めるフラグ、フィールド付きフォーム、未分類のフォーム、URL 型は本文を含まないエラーと `decline` を返す。`turnId` がなければ現在のターンに結び付け、対象のターンが動作中でなければ `cancel` を返す。セッション許可は単発の `accept` として扱う。中断と終了では `cancel` を返す。2026-11-27 参照。[承認要求の生成](https://github.com/openai/codex/blob/rust-v0.172.0/codex-rs/core/src/mcp_tool_call.rs#L2391-L2426) [承認応答の解釈](https://github.com/openai/codex/blob/rust-v0.172.0/codex-rs/core/src/mcp_tool_call.rs#L2559-L2593) [承認メタデータの定義](https://github.com/openai/codex/blob/rust-v0.172.0/codex-rs/protocol/src/mcp_approval_meta.rs) [合成フィクスチャ](../../crates/dgc-daemon/tests/fixtures/README.md)

- 2026-11-27 (M6 Task 4): Claude は `haiku`、Codex は `gpt-6-luna` を親子に指定した。Codex CLI の `model/list` に載る通常モデルのうち、公式の Codex 標準レートで最低のモデルを選んだ。2026-11-27 参照。[Claude Code モデル設定](https://code.claude.com/docs/en/model-config) [OpenAI の Codex レート表](https://help.openai.com/en/articles/11481834-chatgpt-rate-card-business-enterpriseedu-credit-based-pricing) [Codex App Server](https://learn.chatgpt.com/docs/app-server)
- 2026-11-27 (M6 Task 4): 実クライアントの初期化を [MCP フィクスチャ](../../crates/dgc-cli/tests/fixtures/mcp/README.md) に記録した。当時のアダプタは Codex の `mcpServer/elicitation/request` に `-32601` を返した。承認の中継を Task 5 に追加した。2026-11-27 参照。[Codex の MCP elicitation](https://learn.chatgpt.com/docs/app-server#mcp-server-elicitation-requests) [MCP の版の互換性](https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning) [MCP のキャンセル](https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/cancellation)
- 2026-11-27 (M6 Task 3): `--mcp` は有効化専用。CLI の起動単位で `mcp = true` のプロファイルを無効化する指定は設けない。TUI 作成フォームは `profile.list` の有効値を送る。RPC の `ProfileInfo.mcp` は省略時 false として読む。
- 2026-11-27 (M6 Task 3): 親子は同じワークスペース内で親を先に表示し、兄弟は従来の一覧順。非表示の親を持つ子はワークスペース配下で深さを保ち、`↳ parent <short id>` を付ける。TUI の列幅が足りない場合は短い ID の固定接頭辞から省く。TUI の上下移動と `p` は描画順に従い、子からの `←` は表示されている親、親が非表示ならワークスペースを選ぶ。
- 2026-11-27 (M6 Task 3): MCP ツールの承認はプロバイダの設定と通常の権限要求経路に従うことを README に記載。公式資料を同日参照した。[Claude Code の権限](https://code.claude.com/docs/en/permissions) [Codex 設定リファレンス](https://learn.chatgpt.com/docs/config-file/config-reference) [MCP のツール仕様](https://modelcontextprotocol.io/specification/2025-11-25/server/tools#user-interaction-model)
- 2026-11-27 (M6 Task 3 レビュー対応): TUI で親が非表示または親リンクが不正な行は、状態と `[auto]`、`[mcp]` を差し引いてからタイトルに 4–8 セルを確保する。完全な親注記が入る場合に表示し、幅に応じて ID の固定接頭辞を省く。人間向けの `dgc ls` は行末を `depth=N` にそろえ、README ではスクリプト向けに `dgc ls --json` を案内する。

- 2026-11-27 (M6 Task 2): `initialize` で交渉する版は `2025-11-25`、`2025-06-18`。未対応版の要求には `2025-11-25` を返す。
  公式仕様の現行版 `2026-07-28` ではハンドシェイクが廃止された。対応する両版で JSON-RPC バッチは廃止済みのため拒否する。stdio は UTF-8 の 1 行 1 メッセージとする。
  2026-11-27 参照。[MCP 仕様](https://modelcontextprotocol.io/specification) [2026-07-28 の変更点](https://modelcontextprotocol.io/specification/2026-07-28/changelog) [バッチの廃止](https://modelcontextprotocol.io/specification/2025-06-18/changelog) [stdio](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports) [バージョン交渉](https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle)
- 2026-11-27 (M6 Task 2): `dgc mcp` は標準のパス解決と `Client::connect` を使う。`list_agents` はアーカイブ済みも含む子孫の ID、状態、タイトル、プロバイダを返す。
  `wait_agent` は子孫であることを確認してから購読し、購読後に待機に使う状態を読む。`lagged` では購読を作り直す。指定秒数は 300 に切り詰める。
  `last_answer` は最大 4 ページを調べ、開始と完了が記録された直近の正常な回答を返す。

- 2026-11-27 (M6 Task 2 レビュー対応): 対応版は `2025-11-25` と `2025-06-18`。両方式対応のクライアントは stdio の `server/discover` に対する `-32601` を受けて `initialize` に切り替える。
  `2026-07-28` 専用のクライアントは接続できない。`2025-03-26` はバッチ対応が必要なため対応版に含めない。
  2026-11-27 参照。[バージョンの互換性](https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning) [バッチの廃止](https://modelcontextprotocol.io/specification/2025-06-18/changelog)
- 2026-11-27 (M6 Task 2 レビュー対応): ツール呼び出しをリクエスト ID ごとに実行し、`notifications/cancelled` で中断する。stdin の EOF で処理中の呼び出しを中断する。未知のツールと壊れた呼び出しの外形には `-32602` を返す。
  2026-11-27 参照。[キャンセル](https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/cancellation) [ツールのエラー](https://modelcontextprotocol.io/specification/2025-11-25/server/tools)
- 2026-11-27 (M6 Task 2 レビュー対応): Codex の `tool_timeout_sec` を 330 秒から 360 秒に延長する。MCP は状態待機を最大 300 秒、開始時と結果取得の RPC を合算で最大 15 秒に制限する。 [Codex Configuration Reference](https://learn.chatgpt.com/docs/config-file/config-reference)
- 2026-11-27 (M6 Task 2 レビュー対応): `agent.events` に `reverse: true` を追加し、この場合の `since_seq` は排他的な上限とする。既存の前方ページと `tail` の契約を維持し、各方向で既存のページ上限を共用する。
  これにより、サイズが不均一なイベントでもページ間の連続性を保つ。

- 2026-11-27 (M6 Task 1): Claude の `--mcp-config` は単一引数のインライン JSON を使う。
  既存のユーザー MCP 設定も読み込むよう `--strict-mcp-config` は付けない。2026-11-27 参照。[Claude Code CLI reference](https://code.claude.com/docs/en/cli-reference)
- 2026-11-27 (M6 Task 1): Codex の `app-server` の前に `-c` と `mcp_servers.dgc.<key>=<TOML value>` の組を 4 件渡す。
  `command` は文字列、`args` は文字列配列、`env` はインラインテーブル、`tool_timeout_sec` は整数の `330`。
  後続の Task 2 レビュー対応で `tool_timeout_sec` は `360` に、Task 5 レビュー裁定で `required=true` とユーザー承認モードの `default_tools_approval_mode="prompt"` が追加された。
  2026-11-27 参照。[Codex Configuration Reference](https://learn.chatgpt.com/docs/config-file/config-reference)、[Codex Advanced Configuration](https://learn.chatgpt.com/docs/config-file/config-advanced)
- 2026-11-27 (M6 Task 1): `codex-cli 0.172.0` の `codex mcp list -c …` を一時 `HOME` と `CODEX_HOME` で認証情報なしで実行。終了コード 0。
  一覧で `dgc`、コマンド `/tmp/dgc bin/dgc`、引数 `mcp --agent test-agent`、環境変数 `DGC_STATE_ROOT=*****` / `HOME=*****`、状態 `enabled` を確認。
  `--json` では `transport.type = "stdio"`、引数配列、サンプル環境変数の値、`tool_timeout_sec = 330.0` を確認。一時ディレクトリ下の PATH エイリアス作成を省略する警告は出たが、設定は読み取れた。
- 2026-11-27 (M6 Task 1 レビュー対応): MCP に渡す非空の `DGC_STATE_ROOT` は、デーモン起動時に `std::path::absolute` でデーモンの作業ディレクトリを基準に解決する。
  `HOME`、`XDG_STATE_HOME`、`XDG_CONFIG_HOME`、`XDG_DATA_HOME`、`XDG_RUNTIME_DIR` は `DaemonPaths` と同様に絶対パスだけを使う。MCP の起動構成にはこの 6 変数以外を含めない。
  状態ルートや実行ファイルを解決できない場合、およびパスを UTF-8 で表現できない場合は、値を含まない専用の文面で `INVALID_STATE` を返す。2026-11-27 参照。[Rust std::path::absolute](https://doc.rust-lang.org/std/path/fn.absolute.html)
  MCP サーバー名 `dgc` は予約名とする。プロバイダの同名設定と混合または上書きされ得るため、README と AGENTS.md に記載した。
  2026-11-27 参照。[Codex Config basics](https://learn.chatgpt.com/docs/config-file/config-basic) [Claude Code MCP](https://code.claude.com/docs/en/mcp)
- 2026-11-27 (M6 Task 1): MCP には起動時に解決したデーモンの実行ファイルを使う。
  スケジュールと引き継ぎで作るエージェントは、プロファイルを指定した場合も `mcp = false`、`depth = 0`、`parent_id = None`。
  旧エージェントレコードに MCP と深さのフィールドがなければ `false` と `0` で読み込む。

- 2026-11-27 (M6 計画): ユーザー決定。MCP に出すのはサブエージェントの操作だけ（権限応答、スクリプト、スケジュール、プロジェクト、ワークスペースは出さない）。子のモードは親より緩くしない（自動承認系は親が自動承認のときだけ）。MCP は `--mcp` かプロファイルの `mcp = true` で明示したエージェントだけに付ける。子は親と同じワークスペースで動く。

- 2026-11-27 (M5 最終修正): Script trust covers only the exact bytes of `dgc.json`. An agent with
  workspace write access (for example, Codex in `workspace-write` mode or
  Claude with allow rules) can change files the commands execute or read,
  such as `./dev.sh`, `package.json` scripts, `Makefile`, or `build.rs`,
  without changing `dgc.json`. The next `dgc script start` runs those commands
  against the changed files with the daemon's environment, outside any sandbox.
- 2026-11-27 (M5 最終修正): スクリプトの信頼、起動、停止、終了を、適用できるワークスペース ID、スクリプト名、PID、終了コードまたはシグナルで記録する。
  スクリプトの警告にもワークスペース ID とスクリプト名を付ける。
- 2026-11-27 (M5 最終修正): active の保存時刻が現在から計算した次の cron 一致より後なら、発火せずに新しい時刻を保存する。
  paused の次回時刻は保存値と JSON に残し、テキスト表示では `-` とする。

- 2026-11-27 (M5 Task 5): 信頼確認は `script.list` の解析済みの定義と `workspace.list` のパスを表示し、取得済みの原文をそのまま `expected_content` に渡す。
  確認には標準入力と標準出力の両方が端末である必要があり、どちらかが端末でなければ明示の `--yes` が必要。JSON 出力は `script ls` が対応し、原文は含めない。
- 2026-11-27 (M5 Task 5): `script logs` は末尾 64 KiB、`--follow` は保持中のログの先頭から読み、上限まで読んだ場合は次をすぐ取得し、短いページの後は 500 ms 待つ。
  回転で失われた範囲を表示し、オフセットの後退や RPC の失敗時は 1 行のエラーで終了する。ログ出力は改行とタブを保持し、ほかの制御文字と bidi 文字をエスケープする。

- 2026-11-27 (M5 Task 4 レビュー修正): `script.logs` は生バイトの `start_offset` を返す。要求位置より後ろなら、ログ回転などで読み飛ばしたデータがある。
  ページ末尾の未完の UTF-8 文字は次回の読み取りに回し、プロセス終了後の EOF では不正なバイトとして置換する。
  `script.list` は有効なファイルに存在しない実行履歴も `in_file: false`、空の `command`、`cwd: null` で返す。
  重複したスクリプト名は無効。信頼時のファイルエラーは `INVALID_PARAMS` とエラー種別を返し、バイト不一致は `script_file_changed` を返す。

- 2026-11-27 (M5 Task 4): 信頼はプロジェクトごとに直近 16 件の UTF-8 原文を保存し、ファイルのバイト列を比較する。
  `script.start` は信頼確認と起動に同じスナップショットを使う。`script.list` は CLI の信頼確認用に `project_name` を返す。
- 2026-11-27 (M5 Task 4): 実行状態はメモリにのみ保持する。再起動後は `not_running`。
  通常停止とアーカイブではプロセスグループを止め、リーダーが先に終了した場合もグループ内に残ったプロセスは終了させる。
  デーモンがクラッシュするとプロセスが残りうる。この挙動は Task 5 で README に記載する。
- 2026-11-27 (M5 Task 4): ログはデーモンが生バイトで追記し、8 MiB に達したファイルに次のバイトを書き込む直前に回転する。
  `script.logs` のオフセットはデーモンの稼働中は回転をまたいで継続し、再起動後は保持されているログの先頭を起点にする。

- 2026-11-27 (M5 Task 3): `heartbeat ls` と `heartbeat show` のテキスト出力は `agent.get` で `auto_approve` を確認する。
  対象が見つからない場合はエージェント ID を表示する。JSON は既存 RPC の構造を使う。`heartbeat create` も登録前に `agent.get` で確認し、対象が自動承認なら登録成功後に schedule と同じ警告を標準エラーに出す。
  CLI の時刻表示は `format_local` で行う。デーモンが独自の `TZ` で動く場合は CLI に同じ設定が必要。

- 2026-11-27 (M5 Task 2): 新しい RPC と `stop_when_idle` を追加し、プロトコルを v3 に更新する。v2 の hello は `VERSION_MISMATCH`。
  `schedule.list` は `ScheduleListResult` を返す。本文と履歴は `schedule.get` で取得する。`pause` と `resume` は更新後の `Schedule`、`remove` は空オブジェクトを返す。
- 2026-11-27 (M5 Task 2): scheduled agent は初回プロンプトの送信に成功してから実行回数に加える。
  `stop_when_idle` が有効なら、idle かつ待ち行列、アクターの受信コマンド、権限要求が空のときにプロバイダを閉じて stopped にする。中断で idle に戻る場合も同じ。
  ユーザーの `agent.resume` は起動前に `stop_when_idle = false` を保存する。再開後は idle で入力を待てる。
  heartbeat の idle 判定はアクターでも行う。停止時はスケジューラーと進行中の手動実行が終わってからエージェントを止める。
- 2026-11-27 (M5 Task 2): 作成時にプロファイルを展開して設定を保存する。モードを省略した場合は Claude を `manual`、Codex を `workspace-write` に固定する。
  対象のプロバイダが利用できない場合も登録でき、発火時は失敗種別を記録する。heartbeat は対象が存在し、archived 以外であることを登録時に確認する。
- 2026-11-27 (M5 Task 2): 次回時刻は Task 1 の `LocalClock` と `CronExpr::next_after` で求める。DST で飛ぶ分は発火せず、繰り返す分は `mktime` が選ぶ一方だけで発火する。
  停止中などに保存時刻を 120 秒より多く過ぎた場合は `missed` を 1 件記録し、その時点から次回時刻を求める。
  pause は自動実行を止める。手動実行は paused でも可能で、終了するまでは既存の `next_run_at` を保持する。`ended` になった時点で次回時刻を消す。
- 2026-11-27 (M5 Task 2 レビュー修正): name、model、mode、cron は作成時に 256 バイト以下に制限する。モデルとモードは展開したプロファイルにも上限を適用する。一覧では cron の空白を一つのスペースにまとめる。
  自動実行は次回時刻を先に保存してからプロバイダを呼び出す。強制終了で結果を書けなかった回は履歴と回数に残らない場合がある。

- 2026-11-27 (M5 Task 1): `LocalClock` は `Send + Sync`。検索上限はローカル時刻の 5 暦年後の同じ分とし、2 月 29 日の上限は平年の 2 月末に丸める。
  Vixie cron と同様に、日または曜日のフィールドが `*` で始まる場合は両方の一致を要求する。どちらも `*` で始まらない場合は、日か曜日のいずれかの一致で発火する。
  `SystemClock` は既存の `libc` を使う。glibc の繰り返し時刻の選択が直前の変換に左右されるため、ロック内で 1970-01-02 の正午を変換した後、`tm_isdst = -1` で対象の時刻を変換する。
  変換できない Unix 秒は `to_local` で月 0 を返す。cron の探索はそこで終了し、表示には元の Unix 秒を含むエラー文を出す。

- 2026-11-26 (M4 最終レビュー決定): Claude の `rate_limit_event` は `status` / `overageStatus` が `allowed` / `allowed_warning`、または `isUsingOverage` が `true` のとき通知を抑止する。HTTP 429 は引き続き検知する。
- 2026-11-26 (M4 最終レビュー決定): プロトコルを 2 に更新する。バージョン不一致は `dgc daemon stop` を案内し、停止コマンドはインスタンスロックの保持と有効な PID を確認して `SIGTERM` を送る。
- 2026-11-26 (M4 最終レビュー決定): Claude の assistant 行は `is_api_error_message: true`、またはモデルが `<synthetic>` かつ `error` が非 null の場合に `Error` とする。
- 2026-11-26 (M4 最終レビュー決定): 引き継ぎ文の回答抽出では、完了したターンの `TurnCompleted` までを評価し、その後の `RateLimited` や `Error` で回答を除外しない。

- 2026-11-26 (M4 Task 4 レビュー決定): TUI の起動 RPC は確認時の原文を `expected_prompt` として送る。デーモンが再生成した文と異なる場合は `INVALID_STATE`（`handoff_changed`）で作成を止め、TUI は新しいプレビューを取得して再確認を待つ。CLI は `expected_prompt` を省略する。
- 2026-11-26 (M4 Task 4 レビュー決定): 冒頭の指示は先頭 16 KiB と省略表示に収める。引き継ぎ文の回答は上限到達やエラーのないターンから取る。Claude の API エラー行と合成エラー行は、4 KiB 以下の `Error` として記録する。
- 2026-11-26 (M4 Task 4 レビュー決定): 引き継ぎの Git 出力は強制カラー設定を上書きし、失敗したコマンド名を表示する。ログ取得はブロッキングスレッドでエージェント単位のロックを使い、未オープンのログも読み取り専用で扱う。サーバーテストの起動待ちは共通の 10 秒を使い、デーモンが途中終了した場合はそのエラーを即時表示する。

- 2026-11-26 (M4 Task 4): 引き継ぎ文の直近ログは最大 1000 件かつ既存の末尾ページのバイト予算内。
  冒頭の読み取りにはプロトコルの最大入力 1 件分を確保する。初回指示がログのローテーションで失われた場合は欠落を明示する。
  プレビューは読み取り専用で、実行時に引き継ぎ文を作り直す。
  TUI はプレビュー取得後、選択変更後およびリサイズ後に確認キーの猶予を設ける。選んだプロファイルは Task 3 と同様に画面上の設定へ展開する。

- 2026-11-26 (M4 Task 3): 起動プロファイルを明示的に選ぶと、その自動承認モードが適用される。
  設定検証と一覧の判定にはアダプタと同じモード表を使う。TUI は新規エージェントフォームを開くたびに取得し、
  プロファイルを選んだ時点で欄に展開する。作成 RPC には画面上の値を送るため、
  モード欄を空にしてプロバイダ既定へ戻した場合も、選択済みプロファイルから再継承されない。

- 2026-11-26 (M4 Task 2、レビュー決定): Claude の `allowed` と `allowed_warning` は通知を抑止し、`rejected`、未知の文字列ステータス、HTTP 429 を検知する。
  Codex の再試行するエラーは通知を抑止する。リセット時刻は `primary` / `secondary` の 100% 以上のウィンドウから最小値を選び、該当がなければ両方を対象にする。
  両アダプタの理由は ASCII 英数字と `_` の最大 48 文字とし、記録済みシナリオで `RateLimited` が出ないことを明示的に検証する。

- 2026-11-26 (M4 Task 1): TUI は選択時に `tail=2000` を 1 ページ要求し、RPC では直近 1000 件かつ 768 KiB に収まる範囲を返す。
  最後の 1 件だけで予算を超える場合はその 1 件を返す。初回取得までのライブイベントが保留上限を超えた場合は、
  取得済みの末尾から順方向に補う。再接続・lagged 後も初回の取得後は順方向に継続する。
  `logs --tail N --follow` は末尾を表示した直後の seq から購読する。0 件指定では出力を始める位置だけを取得する。
- 2026-11-26 (M4 Task 1): lagged がスナップショット取得中に届いた場合は、再購読後の更新要求を 1 件にまとめ、取得完了後に送る。
  起動エラー・タイムアウト時は M1 Task 8 の起動失敗時の方針を更新し、初期プロンプトを通常のキュー項目として保存してから
  `failed` に遷移する。resume は同じ項目を送信してキューから除く。

- 2026-11-26 (M4 計画): ユーザー決定。M4 はプロファイル・使用量上限時の引き継ぎ・前提修正、スケジュール／heartbeat／ワークスペーススクリプトは M5、エージェント向け MCP は M6。引き継ぎは「上限を検知したら提案し、ユーザーが確認して起動」（自動切替しない）。ワークスペーススクリプトはリポジトリの `dgc.json` に置き、初回と内容変更時に内容（ハッシュ）単位で信頼を確認する。デーモン停止中に過ぎたスケジュールは実行しない（記録のみ）。

- 2026-11-26 (M3): Emacs 連携（`elisp/`、旧 `dgc exec` に依存）は削除する（ユーザー決定）。旧エージェント評価・修復受け入れツールと関連文書は削除し、AGENTS.md の Product priority をオーケストレーター向けに書き直す（ユーザー決定）。
- 2026-11-26 (M3 Task 1, 実装者判断): `scripts/check-test-integrity.py` とそのテストは削除した。検査 3 種（`DOGE_SKIP_HTTPTEST`、
  `Skipping httptest-based test` の文言、`src/llm/...` の HTTP 回帰テストへの `#[ignore]`）はすべて旧ランタイム固有で、新 crate に流用できる
  汎用検査が無かったため（計画の「汎用検査が無ければ checker ごと削除」）。
- 2026-11-26 (M3 Task 1, 実装者判断): `scripts/check-sensitive-logging.py` は削除せず付け替えた。対象は `crates/dgc-daemon/src/provider/`、
  `crates/dgc-daemon/src/agent.rs`、`crates/dgc-daemon/src/agent/`、`crates/dgc-cli/src/tui/`（プロンプト・エージェント出力・権限要求を扱う範囲）。
  禁止識別子と抽出規則は従来のまま。付け替え時点で 13 ファイル・tracing 呼び出し 76 件に誤検出なし。対象が 0 ファイルになった場合は
  合格ではなく失敗にした（モジュール移動で無言の no-op にならないように）。
- 2026-11-26 (M3 Task 1, 実装者判断): `check-agent-guidance.py` のリンク検査は、ルートが git のトップレベルなら追跡済みの Markdown だけを
  対象にする（CI が見るのは追跡済みファイルだけ。ユーザーの未追跡メモ `docs/ai/audit-2026-10-29.md` は削除した `src/` へリンクしており、
  触らない約束なので検査対象から外す必要があった）。git でない場合（テストの一時ディレクトリ）は従来どおり全ファイル。
  skills は 0 件でも合格、`docs/tool-output-contract.md` は存在すれば検査。旧ツールカタログ検査は削除。
- 2026-11-26 (M3 Task 1): 削除したファイルへのリンクが残る文書（README の Emacs 節、`docs/ai/evaluation.md`、`docs/ai/repair-acceptance.md`、
  `docs/ai/develop-investigation-2026-10-11.md`）は、リンク記法だけをコード表記に変えた。文書の書き直し・削除は Task 2。
- 2026-11-26 (M3 Task 1): macOS の集中テスト（`verify.sh macos`）のフィルタは `process_group`、`terminate_`（プロセスグループと
  SIGTERM→SIGKILL）、`socket`（unix ソケットのモード・残骸・パス長）、`hello`（全接続が通る peer credential 検査を経る RPC）、
  `autostart`（デーモンの自動起動）、`tui::`。各フィルタが 1 件以上に一致することを Linux で確認済み（下の検証記録）。
  （最終レビュー修正で置き換え。下の 2026-11-26 M3 最終レビュー修正 2 を参照）
- 2026-11-26 (M3 Task 2): README は `dgc` オーケストレーターだけを説明する（約 430 行。旧ランタイムの節はすべて削除）。M1/M2 でレビュー済みの
  節を土台にし、各コマンド・フラグは `target/debug/dgc --help` と各サブコマンドの help、キーと挙動は `crates/dgc-cli` の実装で確認した。
  追加した記述: 目的（ローカル専用・認証情報に触れない）、要件と動作確認版、`cargo install --locked --path crates/dgc-cli`（実行して確認）、
  `daemon run` のフォアグラウンドは stderr にログ、オンデマンド起動のデーモンは起動したコマンドの環境を引き継ぐ、デーモン停止で
  プロバイダのプロセスが終わり再起動後は `stopped`、ロードマップ（M4/M5/フェーズ B）。Codex の権限ダイアログの要約に「コマンド」を足した
  （`provider/codex.rs` の doc どおり。M2 の文はコマンド承認を書き漏らしていた）。
- 2026-11-26 (M3 Task 2): AGENTS.md・workflow.md・architecture.md は新 crate の規則と構成に書き直した（skills なし。ガイダンスの表は
  architecture、workflow、設計書、fixtures README を指す）。削除: 計画の一覧どおりの旧 `docs/ai/` 文書、`docs/tool-output-contract.md`、
  `docs/mcp-3x-migration.md`、`docs/ai/skills/`（5 skills）と `.agents/skills`・`.claude/skills`・`.opencode/skill` のリンク
  （ホスト側のディレクトリも残らない）。`docs/ai/fixtures/` には無視対象の `__pycache__` だけが残ったので消した。
  （修正 1 で、`.gitignore` の skills 用の un-ignore 行と `check-agent-guidance.py` の skills 検査も削除。下記。）
- 2026-11-26 (M3 Task 2 修正 1、コントローラ裁定): `docs/orchestrator/m2-tui-screen.txt` は説明文（見出し・キャプチャの説明行）だけ
  `dgc-next` を `dgc` にし、キャプチャした画面は一切書き換えない（キャプチャ 16 のステータス行は `dgc-next daemon start` のまま）。
  ファイル先頭に、キャプチャは改名前のもので画面はそのままであることを注記した。改名漏れの `rg` 検査はこのファイルのキャプチャを除外する。
- 2026-11-26 (M3 Task 2 修正 1): ガイダンスの不変条件の記述を実装に合わせた。(a) プロンプト・エージェント本文の保存先は
  `events.jsonl` だけではなく、エージェントの 0600 の状態ファイル（`events.jsonl`、キューの `queue.json`、既定でプロンプト 1 行目になる
  title を持つエージェントレコード）。tracing と `daemon.log` には出ない。(b) 権限: dgc は利用者の代わりに承認しない。プロバイダが出した
  要求は利用者を待ち、interrupt / shutdown のときだけ deny / cancel で取り消す。要求なしで何が動くかはプロバイダの mode と利用者の
  プロバイダ設定が決める（Codex `workspace-write`、Claude の allow ルール）。(c) オンデマンド起動のデーモンは起動したコマンドの環境を
  引き継ぎ、クライアントの環境はソケットで送らない。
- 2026-11-26 (M3 Task 2 修正 1): skills の残骸を削除。`.gitignore` の `.claude/skills/`・`.opencode/skill/`・`.agents/skills/` の
  un-ignore をやめ、`.claude/`・`.opencode/`・`.agents/` を丸ごと無視する（個人の skills や設定が追跡対象にならないように。`!CLAUDE.md` は残す）。
  `check-agent-guidance.py` から skills 検査（HOSTS、`valid_description`、`check_skills`）と `docs/tool-output-contract.md` の任意検査を
  削除し、リンク検査と CLAUDE.md 検査は `check_guidance` に改名して残した。CI・ラッパー一致と workflow.md のコマンド検査はそのまま。

- 2026-11-26 (M3 Task 1): ルート `Cargo.toml` は仮想ワークスペース。`[workspace.dependencies]` の既存エントリは全て新 crate が使っており
  削除なし。`[profile.*]` はもともと無い。`.gitignore` は追跡していた `.doge/config.toml` の例外を外し、開発機に残る旧状態のために
  `.doge/` の無視は残した。CI の ripgrep 導入ステップ（旧 search ツールのテスト用）は削除。

- 2026-11-26 (M2): TUI の画面構成はサイドバー（プロジェクト／ワークスペース／エージェントのツリー）+ 選択エージェントのストリームと入力欄（ユーザー決定）。`dgc-next tui` と引数なしの `dgc-next` で起動。

- 2026-11-25: 信頼境界は UID。dgc が起動したエージェントは信頼する（ユーザー決定）。
- 2026-11-25: 権限の自動承認系 mode は M1 から `--mode` 明示で使える（設計者判断）。
- 2026-11-25: `dgc-protocol` に ID 生成のため `uuid` 依存を置く（設計書 §5.1 の表への追加）。
- 2026-11-25 (M0): `[workspace.dependencies]` には使用中のものだけ置く（現在 `clap` のみ）。
  M1 の各タスクで最初に使うときに追加する（バージョンはルートパッケージの宣言と同一にする）。
  注: 未使用依存の警告は PATH 上の Cargo 1.100 で出たもので、固定の 1.99.0 では出ない
  （最終レビューで確認）。判断の理由は「使うものだけを宣言する」こと。
- 2026-11-25 (M0): 新バイナリはルートから `cargo run -p dgc-cli --bin dgc-next` で起動する
  （ルートパッケージが default-run のため `--bin` だけでは見つからない）。
- 2026-11-25 (M0): 作業は `feat/orchestrator` ブランチで行う（別 worktree は旧 crate の
  再ビルドが重いため作らない）。

- 2026-11-25 (M1 Task 1): `[workspace.dependencies]` に `serde`（derive）、`serde_json`、`uuid`
  （`default-features = false`）を追加。`dgc-protocol` は uuid の features `std`, `v7` を有効にする
  （`Uuid::now_v7` は `std` を要する）。
- 2026-11-25 (M1 Task 1): ID の文字列形式は `prj_` / `ws_` / `agt_` / `perm_` + uuid v7 の 32 桁小文字 hex
  （ハイフンなし）。`FromStr` と serde の deserialize が接頭辞と本体を検証する。
- 2026-11-25 (M1 Task 1): 切り詰めは protocol crate の関数で提供する: `truncate_summary`（4096 バイト、
  UTF-8 境界）、`PendingPermission::new`（`raw` は直列化 64 KiB 超で `{"truncated":true}`）、
  `EventKind::tool_call` / `tool_result`。`Response` は計画どおり `jsonrpc` フィールドを持たない。
  `AgentEventsParams` の `since_seq` 既定 0、`limit` 既定 1000（`clamped_limit()` で上限適用）。
- 2026-11-25 (M1 Task 2): `[workspace.dependencies]` に `dgc-protocol`（path）、`libc`、`thiserror`、`toml`、
  `tempfile`（dev）を追加（バージョンはルートパッケージと同一）。`tracing` と `tokio` は未使用のため追加していない。
- 2026-11-25 (M1 Task 2): `DaemonPaths::from_vars(get)` を追加し `from_env` はそれを呼ぶ（環境変数に触れずにテストするため）。
  空文字・相対パスの XDG/HOME 値は未設定扱い（XDG 仕様）。ソケットパス上限は 100 バイトで `from_env`/`from_vars` のみ検査し、
  `under(root)` は検査しない。
- 2026-11-25 (M1 Task 2): `write_atomic` は対象パスまたは親ディレクトリが symlink なら Err（rename が symlink を
  黙って置換するのを防ぐ）。Store の読み取りも `O_NOFOLLOW`。`InstanceLock` は open で truncate せず、flock 取得後に pid を書く。
  Store の `list_*` は壊れたファイル・未知 version を Err にする（黙って読み飛ばさない）。
- 2026-11-25 (M1 Task 2 修正): 上記を変更。`list_*` は読めない/壊れた/未知 version のエントリを読み飛ばし、
  `tracing::warn!`（ファイル名とエラー種別のみ、内容は出さない）を出して残りを返す（1 ファイルの破損でデーモン起動時の
  復元を止めないため、コントローラ判断）。`get_*` は従来どおりその id のエラーを返す。`[workspace.dependencies]` に `tracing = "0.1"` を追加。
- 2026-11-25 (M1 Task 3): `EventLog::open(agent_dir, agent_id, max_bytes)`（event に agent_id を付けるため引数追加）。
  `dgc_daemon::time::{now_rfc3339, format_rfc3339}` を追加（chrono なし、UTC、ミリ秒、days-from-civil）。後続タスクで再利用する。
  ローテーションは「追記前に現サイズ + 新行 > max_bytes かつ現ファイルが空でない」とき `events.jsonl` → `events.1.jsonl`
  （既存 `.1` は rename で置換）。1 行が max_bytes を超えても新ファイルへ書く。ファイルは 0600、`O_NOFOLLOW`（symlink は
  `EventLogError::Symlink`）。open 時に末尾が改行でなければ改行を足す（クラッシュで切れた行が次のイベントを巻き込まないため）。
  現ファイルが空で `.1` のみ存在する場合は `.1` の最後の有効行から seq を復元する。
- 2026-11-25 (M1 Task 4): `[workspace.dependencies]` に `tokio`（`default-features = false`、バージョンはルートと同一）を追加。
  `dgc-daemon` は features `io-util`, `macros`, `process`, `rt`, `sync`, `time` のみ有効化。
  `ChildProcess` は `process_group(0)`（pre_exec 不要）で新グループのリーダーにし、`kill_on_drop(false)`、`Drop` でグループへ SIGKILL。
  `terminate`/`wait` はリーダーを回収した直後にグループの残りへ SIGKILL してから PGID を手放す（`wait` も同様。PGID 再利用による誤爆を避けるため）。
  行読み取りは 16 MiB 超を読み捨て `Oversized { bytes }`（改行なしの最終行は EOF で配信、空なら配信しない）。エラー型は `process::ProcessError`。
- 2026-11-25 (M1 Task 5): `dgc-daemon` の tokio features に `net` を追加（依存クレートの追加なし）。
  `run_daemon(paths, config, shutdown: watch::Sender<bool>)`（コントローラ裁定 R1）。`Dispatcher` トレイトは作らず具体型
  `DaemonDispatcher::call(&self, &ConnCtx, method, params)`（`hello` は接続状態を持つため接続層で処理し、`daemon.status` /
  `daemon.shutdown` をディスパッチャが処理）。`daemon.shutdown` は応答を書き終えた後に接続層が `request_shutdown()` で true を送る。
  `Response.id` は u64 のため、id 不明の PARSE_ERROR / INVALID_REQUEST 応答は id 0。hello 前の不正入力は PARSE_ERROR ではなく
  INVALID_REQUEST で close。1 行 > `MAX_MESSAGE_BYTES`（改行除く）は無応答で close。送信は接続ごとに有界 mpsc（1024）1 本の
  writer タスク。応答は `send().await`（破棄しない）、通知は `ConnCtx::notify` の `try_send`（満杯で false。購読の破棄と `lagged` 送信は Task 13）。
  終了時は accept 停止、接続を最大 2 秒で flush、ソケットファイル削除、lock 解放の順。ソケットパスが socket 以外なら
  `DaemonError::SocketPathOccupied` で起動拒否（削除しない）。`run_daemon` / `DaemonError` は `server` モジュールで定義し lib.rs から再エクスポート。

- 2026-11-25 (M1 Task 6): `[workspace.dependencies]` に `dgc-client`、`dgc-daemon`（path）と `tracing-subscriber`
  （`default-features = false`、バージョンはルートと同一。`dgc-cli` が `fmt` のみ有効化）を追加。
  逸脱: `dgc-client` は `dgc-daemon`（`DaemonPaths` と `ensure_private_dir` のため）と `libc`（`pre_exec(setsid)` と `O_NOFOLLOW`）に
  依存する。設計書 §5.1 の「tokio, dgc-protocol」だけでは、仕様の `Client::connect(&DaemonPaths)` と自動起動を実装できないため。
  `dgc-cli` は `serde` に依存しない（`serde_json` のみ）。`libc` と `tempfile` は `dgc-cli` の dev-dependency（テストの後始末用）。
- 2026-11-25 (M1 Task 6): 自動起動は `exe daemon run` を `setsid` 付きで起動する（`--detach` は子ではなく呼び出し側の
  `connect_or_spawn` の動作）。起動ログは `<state>/daemon.log`（0600、O_APPEND、O_NOFOLLOW）。接続失敗のうち
  ソケット欠如と接続拒否のときだけ起動し、50ms 間隔で最大 5 秒再接続する。`Client::call` は 1 要求ずつで、応答待ち中の通知は
  最大 256 件バッファして `subscribe` が先に配信する（超過分は古いものから捨てる）。クライアントの 1 行上限も `MAX_MESSAGE_BYTES`。
  `daemon stop` はソケット消滅に加えて instance lock が解放されるまで最大 5 秒待つ（直後の自動起動がロック競合で負けないため）。
  `--json` は `Cli` の global フラグ（`daemon status --json` でも可）。
- 2026-11-25 (M1 Task 7): 依存クレートの追加なし。`dgc-protocol` に `ProjectAddParams`、`ProjectRemoveParams`、
  `WorkspaceListParams`、`WorkspaceArchiveParams` を追加（コントローラ裁定）。結果は `project.list` → `{"projects":[..]}`、
  `workspace.list` → `{"workspaces":[..]}`（active のみ）、`workspace.archive` → archived の `Workspace`。
  `WorkspaceManager`（`workspace.rs`、`WorkspaceError` が NOT_FOUND / INVALID_PARAMS / INVALID_STATE / INTERNAL に対応）と
  パラメータ解析・エラー写像の `handlers.rs` を追加し、`DaemonDispatcher::new` が `Arc<WorkspaceManager>` を受け取る。
  `run_daemon` は lock 取得直後（bind 前）に `Store::open` する（`DaemonError::Store` を追加）。
- 2026-11-25 (M1 Task 7): `is_managed_path(path, worktrees_dir)` は「両方絶対、`.`/`..` なし、component 単位の prefix、
  かつ `<repo-key>/<slug>` の 2 階層以上下」を字句で確認し、さらに存在する最長の祖先を `canonicalize` した結果でも同じ検査を行う
  （symlink 脱出と dangling symlink は拒否）。削除は `owned` かつ `isolation == worktree` かつ managed のときだけ。
  managed 外の owned workspace は警告ログのうえディスクに触れず archived にする。worktree 削除（`git worktree remove --force`）が
  失敗したら何も archived にせず INTERNAL（stderr 末尾 4096 バイト以内）。ブランチ削除（`git branch -D`）の失敗は警告ログのみで
  archive は成功扱い。archive は冪等。（下の 2026-11-25 修正で、リポジトリ全体の `git worktree prune` とブランチの無条件削除は廃止。）
  `base_ref` には解決済みコミットのフルハッシュを保存する（設計書 §データモデルの「解決済み」）。
  `local` workspace に `branch`/`base_ref`/`slug` を渡すと INVALID_PARAMS。slug は `[A-Za-z0-9._-]` 1〜128 文字、先頭 `.` 不可
  （明示 slug も同規則、省略時は branch を同規則で置換）。ユーザー指定の ref/branch は `-` 始まりを拒否し git の option と
  解釈させない。git は `tokio::process::Command`（`kill_on_drop`、30 秒、`GIT_TERMINAL_PROMPT=0`、`GIT_DIR` 等を除去）で実行する。
  変更系操作は `tokio::sync::Mutex` で直列化する。archive 時のエージェント archive は Task 13 で接続（コード内 TODO）。
- 2026-11-25 (M1 Task 7): `crates/dgc-cli/tests/common/mod.rs` に Task 6 の `TestEnv` を移して `daemon_cli.rs` と共有（挙動変更なし）。
  README に `project` / `workspace` コマンドを追記。
- 2026-11-25 (M1 Task 7 修正 1): 計画の欠陥の訂正（コントローラ裁定）: `repo_key` の uuid 部は先頭 12 桁（uuid v7 のミリ秒
  タイムスタンプ部）ではなく**末尾 12 桁**（ランダム部）を使う。
- 2026-11-25 (M1 Task 7 修正 1): archive の後始末は dgc 自身の git 状態に限定する。リポジトリ全体の `git worktree prune` は
  使わない（ユーザーの欠けた worktree の登録まで消すため）。削除前に `git worktree list --porcelain -z` でこの workspace の
  path のエントリを探し、(a) ディレクトリが存在する、または stale エントリがあるときだけ `git worktree remove --force <path>`
  （欠けたディレクトリでも成功する）、(b) ブランチは、そのエントリが記録どおりの `refs/heads/<branch>` をチェックアウトして
  いる場合だけ `git branch -D`。エントリ無し・別ブランチ・detached HEAD なら archive は行い、ブランチは残して警告ログ（id のみ）。

- 2026-11-25 (M1 Task 8): 依存クレートの追加なし。`provider/mod.rs`（トレイトと共通型）、`agent.rs`（`AgentManager`）、
  `agent/actor.rs`（エージェントごとの actor。`agent.rs` が 700 行を超えたためコントローラ裁定どおり分割）。
  構成: 生存中のエージェント 1 つにつき tokio タスク 1 つ（actor）が `ProviderSession` と queue を持ち、manager は mpsc の
  コマンド + oneshot の応答で操作する。コマンドは actor がその時点の状態で評価するため、`starting` 中の send/interrupt/archive は
  起動完了後に処理される（待つ）。レコードは毎回 Store に保存し `get`/`list` は Store を読む。イベントは EventLog に追記してから
  全体 1 本の broadcast（容量 1024）へ送る。`subscribe(agent)` の引数は参考値で、絞り込みは受信側の責務。
  生存していないエージェントの変更と actor の最終遷移は `live` ロック下で行う（resume との競合防止）。
- 2026-11-25 (M1 Task 8): `AgentError` は `NotFound(&'static str)`（`agent`/`workspace`/`permission`）、
  `InvalidState { state: String }`（エージェント状態の snake_case、または `workspace_archived`）、`InvalidParams(String)`、
  `Provider(String)`、`Storage(String)`。`code()` で RPC コードに写像（Provider/Storage は INTERNAL）。
  `ProviderError` は `Spawn`/`Io`/`Protocol`（String）と `Exited`。公開 API の形: `create`/`resume`/`archive` は `Agent` を返す
  （create/resume 直後は `starting`）、`interrupt` は `()`、`events_page(&AgentEventsParams)`（`clamped_limit()` を適用）、
  `recover_on_startup()`（全件処理して最初のエラーを返す）、`shutdown_all(grace)`（各 session を shutdown して `stopped`、
  最大 grace + 0.5 秒待つ）。
- 2026-11-25 (M1 Task 8): アダプタの契約（Task 11/12 向け、`provider/mod.rs` の doc に記載）: `ProviderError` の文言にプロンプト・
  出力本文を含めない。`Exited` は `shutdown` 以外でプロセスが終わったときに 1 回だけ出す（イベントチャネルが `Exited` なしに
  閉じても予期せぬ終了扱い）。`interrupt` が返った後に中断したターンの `TurnCompleted` を出さない。interrupt 時に未解決の権限要求は
  manager 側で `cancelled` にするので、プロトコル上の応答が必要ならアダプタが返す。`start` はハングしない。
- 2026-11-25 (M1 Task 8): 状態機械の細部（ブリーフに無い部分の判断）: create は `state_changed{starting}` と
  `user_message{初期プロンプト, queue}` を記録してから起動する。起動失敗・初期/queue 先頭の送信失敗・`Exited` は `error`
  イベント（4096 バイトで切り詰め）を出して `failed`（`last_error` に同じ文言。`Exited` は stderr 末尾、空なら定型文）。
  起動失敗時の初期プロンプトの扱いは M4 Task 1 の決定事項を参照。ユーザーの send がプロバイダエラーになった場合は状態を変えずに
  `Provider` エラーを返す（後続の `Exited` で failed になる）。interrupt 後の送信が失敗したら `idle`。
  `waiting_permission` 中の `TurnCompleted` も `running` と同様に扱い、残った保留権限は cancelled にする。
  resume は workspace が active であることを確認し、`last_error` を消す。queue.json の読み込みは `O_NOFOLLOW`、未知 version は
  `Storage` エラー。

- 2026-11-25 (M1 Task 8 修正 1): プロバイダ呼び出しに上限を設ける。`agent::ProviderTimeouts { start, call }`
  （既定 `PROVIDER_START_TIMEOUT` = 60 秒、`PROVIDER_CALL_TIMEOUT` = 30 秒、`AgentManager::with_timeouts` で上書き。テストは 300ms）。
  actor は `start` と全 session 呼び出し（send_user/steer/interrupt/respond_permission）を `tokio::time::timeout` で囲み、超過は
  `ProviderError::TimedOut(call)`（文言 `provider <call> timed out`、本文なし）。呼び出し元には `Provider` エラーを返した後、
  エージェントを `failed` にして session を shutdown する（詰まった session が archive を含む以後の操作を塞がないため）。
  `shutdown` は従来どおり grace（archive/failed 時 5 秒）で打ち切る。
- 2026-11-25 (M1 Task 8 修正 1): interrupt 前に溜まったイベントの扱い。`interrupt()` が返った直後に session のイベントを
  `try_recv` で読み切り、`TurnCompleted` は状態遷移なしで記録、`PermissionRequested` は破棄（WaitingPermission にしない）、
  `Exited`（またはチャネル切断）は送信を中止してメインループで failed にする。その他は通常どおり記録。actor の `select!` は
  `biased;` でプロバイダイベントを先に処理する（先に届いた TurnCompleted を後のコマンドより先に適用するため。イベントが
  途切れなく来る間はコマンドが待たされる）。アダプタ契約（`provider/mod.rs`）に「interrupt 後に中断ターンの
  TurnCompleted/PermissionRequested を出さない」「全メソッドは有限時間で終わる」を追記。

- 2026-11-25 (M1 Task 9): 実プロバイダの wire 形式を記録した（`crates/dgc-daemon/tests/fixtures/`、詳細と全形状は同 README の
  Wire notes）。Claude 2.1.332 は stdio で権限要求を出せたので、設計書 §8.1 のフォールバック（`dgc-next permission-bridge`）は不要。
  計画の「予想」との差分（実測を正とする）:
  - Claude: `--permission-prompt-tool stdio` は `--help` に無いが**必須**。無いと承認が必要なツールはホストに問い合わせず自動拒否
    （`system/permission_denied`）。`system/init` は起動時 1 回ではなく**ターンごと**に出る。`assistant` は content ブロック
    ごとに 1 行。SessionStart フックの `system/hook_*` 行が initialize 応答より先に出うる。中断は `control_response`
    `{"still_queued":[]}` → `[Request interrupted by user]` の user 行 → `result{subtype:"error_during_execution",is_error:true}`
    で、プロセスは次のターンを受け付ける。不正モデルの `result` は **`subtype:"success"` かつ `is_error:true`**（成否は `is_error`
    で判定）、stdin を閉じた後の終了コード 1。`--resume` は同じ `session_id` を継続。レート制限は `rate_limit_event`
    （`rate_limit_info.status` 等）が API 呼び出しごとに出る。観測値は `allowed` のみ。
  - Codex: メッセージに `jsonrpc` フィールドは無い（送らなくてよい）。通知はトップレベルに `emittedAtMs` を持つ。サーバー要求
    （承認）の id は 0 始まりで dgc の要求 id と番号空間が別（`method` の有無で区別）。`on-request`+`workspace-write` では
    ワークスペース内コマンドに承認要求が出ない（コマンド承認は `untrusted` で、ファイル変更承認は `on-request`+`read-only` で記録）。
    コマンド承認の `availableDecisions` は `accept` / `acceptWithExecpolicyAmendment` / `cancel` で、`decline` と
    `acceptForSession` は提示されなかった（Task 12 の Deny→`decline`、AllowForSession→`acceptForSession` はコマンドでは未検証）。
    `item/fileChange/requestApproval` の params に差分は無く、同じ `itemId` の `item/started`（fileChange）の `changes` にある。
    使用量は `turn/completed` ではなく `thread/tokenUsage/updated`。`account/rateLimits/updated` は制限に達していなくても毎応答出る
    （到達判定は `rateLimitReachedType` 等で行う必要があるが、到達時の値は未観測）。中断・steer で途中の agentMessage には
    `item/completed` が来ない。`thread/resume` は `excludeTurns: true` 推奨（無いと `deprecationNotice`）。不正モデルは
    thread/start・turn/start とも成功し、ターン中に `error{codexErrorInfo:"modelNotFound",willRetry:false}` →
    `turn/completed{status:"failed"}`。アクティブターン無しの steer/interrupt は JSON-RPC エラー `-32600`。
  - 未観測: 両プロバイダのレート制限到達時の値、未ログイン時のエラー（ユーザーのログアウトはしない方針）、Claude の
    `--permission-mode` 指定時と initialize 省略時の挙動、Codex のコマンド承認への `decline`/`acceptForSession`。
- 2026-11-25 (M1 Task 10): `dgc-fake-provider`（`src/bin/`、同期、serde_json のみ）の形式は `crates/dgc-daemon/tests/fixtures/fake/README.md`。
  ブリーフ外の追加: `expect_args`（argv の順序付き部分列、`${ANY}` 可、先頭行のみ、不一致 exit 3）、`expect_eof`、`//` コメント行、
  環境変数 `DGC_FAKE_TIMEOUT_MS`（既定 10 s、超過 exit 4）。exit 2 は形式エラー、5 は stdio 失敗。
  アダプタ用シナリオは Task 11/12 で `tests/fixtures/` 配下に書く（ブリーフの `*/scenarios/` ではなく、本タスクの自前シナリオは `fake/`）。
- 2026-11-25 (M1 Task 11): 依存クレートの追加なし。`provider/claude.rs` の `ClaudeAdapter`（wire 型は同ファイルの `mod wire`）。
  イベント対応はモジュール doc に記載: `system/init`（毎ターン）→ `SessionStarted`、`assistant` の text ブロック →
  `AssistantText{final:true}`、tool_use → `tool_call`（要約は `command`/`file_path`/`notebook_path`/`path` のいずれか、無ければ
  input の compact JSON）、`user` の tool_result → `tool_result`、`result` → `TurnCompleted{usage}`（`is_error:true` なら先に
  `Error`。文言は `result` 文字列、無ければ subtype/terminal_reason）、`rate_limit_event` は破棄（`RateLimited` は TODO(M4)）、
  16 MiB 超の行 → `Error` で継続、未知の type はログに type のみ。`can_use_tool` 以外の control_request には
  `{"subtype":"error"}` の control_response を返す（Agent SDK の形。未記録）。
  中断: 未回答の権限要求に deny を返してから `interrupt` を送り、応答時点で応答待ちのターン数だけ後続の `result` を捨てる
  （その間の `can_use_tool` は deny で自動回答し通知しない）。中断されたターンも必ず `result` を 1 つ出す前提（記録どおり）。
  修正 1: 応答待ちのターンが無ければ interrupt を送らずに Ok を返す（アイドル時の interrupt は未記録）。中断した全ターンが
  `system/init` 済みだったなら、次の `system/init` で破棄を打ち切る（CLI はターンを順に処理するので、中断したターンの
  `result` はそれより前に来るはず。来なかった分は応答待ちから外す）。未開始のターンを中断した場合は warn を出し従来の規則のまま。
  `start` は initialize を 20 秒で打ち切り、起動中にプロセスが終わったら stderr 末尾を含む `ProviderError::Spawn` を返す。
  `shutdown` は stdin を閉じて最大 1 秒待ち、残っていれば `terminate(2 秒)`。セッション drop でプロセスグループを kill する。
  シナリオ `tests/fixtures/claude/scenarios/*.jsonl` は記録から機械変換（dgc が振る control request id を `${ANY}` + capture）。
  `login_error.jsonl` と `crash_mid_turn.jsonl` の終わり方は合成（未ログインは未記録のため、initialize を読んで stderr に出して exit 1）。
- 2026-11-25 (M1 Task 12): 依存クレートの追加なし。`provider/codex.rs` の `CodexAdapter`（`new` / `with_program`、起動は
  `<prefix_args> app-server`）。対応の詳細はモジュール doc。コントローラ裁定に従ったブリーフからの変更:
  - mode に `untrusted`（approvalPolicy `untrusted` / sandbox `workspace-write`）を追加（コマンド承認を得るため）。
    `full-access` だけが auto_approve。`workspace-write` + `on-request` ではワークスペース内コマンドは承認なしでサンドボックス実行（Codex 既定）。
  - Decision は `availableDecisions` があればそれに従う: Allow→`accept`、AllowForSession→提示されていれば `acceptForSession`、
    無ければ `accept`、Deny→提示されていれば `decline`、無ければ `cancel`（`cancel` は Codex 側でターンも中断する）。
    fileChange 承認にはリストが無いので Deny は `decline`。
  - `account/rateLimits/updated` は毎応答出るので `RateLimited` にせず破棄（TODO(M4): `rateLimitReachedType != null` が候補だが未観測）。
    テスト名は `codex_rate_limit_event_routine_update_is_dropped`。
  - 受信行は形で分類（`method`+`id` = サーバー要求、`method` のみ = 通知、`result`/`error` のみ = dgc の要求への応答）。
    dgc の要求 id は 1 から単調増加、各要求は `RPC_TIMEOUT`（20 秒）で打ち切り。
  - ターンは id で追跡（`turn/start` の `result.turn.id` / `turn/started`）。steer は実行中ターンがあれば
    `turn/steer{expectedTurnId}` で true、無ければ送らず false（ターン終了で拒否された場合も false。-32600 は `turn/completed` より先に来うるので、コードで判定する。修正 1）。
    interrupt は実行中ターンが無ければ何も送らない。あればそのターンの未回答承認に Deny 対応の値（`cancel`/`decline`）を返してから
    `turn/interrupt{turnId}`。応答（`{}`、またはターンが先に終わった場合の -32600）後はそのターン id の `turn/completed`・通知・承認を
    破棄する（承認は同様に自動回答）。他のターンには影響しない。
  - 本文は `itemId` ごとに集約し `item/completed` で `AssistantText{final:true}`。完了しない item（steer で打ち切られた旧 item、
    中断されたもの）は次の agentMessage 開始・中断応答・ターン終了時に `final:false` で出す。1 MiB を超えたら `final:false` で分割。
  - commandExecution / fileChange の item は `tool_call`（名前は item type、要約はコマンド / `<kind> <path>`）と `tool_result`
    （出力または status。`completed` かつ exit 0 以外はエラー）にする（Claude アダプタと揃えるためのブリーフ外の追加）。
    承認要求の要約はコマンド文字列、fileChange は先行する `item/started` の changes。`provider_request_id` はサーバー要求 id の JSON 文字列（`"0"`）。
  - `TurnCompleted.usage` はそのターン id の最新 `thread/tokenUsage/updated`。`status:"failed"` は直前の `error` 通知
    （`willRetry:false`）の文言で `Error` を先に出す。`turn/completed` の `items` は使わない。
  - resume は新プロセスで `thread/resume{threadId, model?, excludeTurns:true, approvalPolicy, sandbox}`（deprecationNotice と
    旧ターンの再送を避ける）。`approvalPolicy`/`sandbox` は mode の値を常に送る（未指定は workspace-write / on-request。0.172.0 の
    スキーマにあるが未記録。2026-11-26 最終レビュー修正 5 で「mode 指定時のみ」から変更）。
  - シナリオ `tests/fixtures/codex/scenarios/`: simple_turn / command_approval_accept / file_change_decline / interrupt / steer は記録から
    機械変換（dgc の要求 id は `${ANY}` + capture、`turn/start` の `effort` と `thread/start` の `cwd` は照合しない）。error は記録の
    17〜20 行目（アクティブターン無しの steer/interrupt）を除外。resume は resume_exclude_turns 全体 + resume の 21〜50 行目の合成。
    unknown_server_request / crash_mid_turn / interrupt_then_next_turn / interrupt_cancels_pending_approval は合成（ヘッダに明記）。

- 2026-11-25 (M1 Task 13): 依存クレートの追加なし。`dgc-protocol` に `AgentIdParams{id}`（agent.get / interrupt / archive / resume）、
  `AgentListParams{include_archived}`（既定は archived を除く）、`PermissionListParams{agent_id?}`、`UnsubscribeParams{agent_id?}`
  （指定なしでその接続の全購読を止める）を追加。`LaggedParams.agent_id` を `Option` に変更（全エージェント購読の `lagged` は
  `{agent_id:null, next_seq:0}`）。結果は `agent.list` → `{"agents":[..]}`、`permission.list` → `{"permissions":[..]}`、
  `agent.events` → `{"events":[..]}`、`agent.send` → `{"outcome":..}`、`agent.interrupt` / `permission.respond` / `subscribe` /
  `unsubscribe` → `{}`、create / get / archive / resume → `Agent`。`AgentError` → `RpcError` は `From`（`code()` と表示文言）。
- 2026-11-25 (M1 Task 13): 購読（`subscription.rs`）: 接続ごとに agent フィルタ（`None` = 全体）をキーとする task。同じキーの再購読は置換。
  broadcast の受信口を取ってから backfill し、`since_seq`（agent 指定必須、無ければ INVALID_PARAMS）の backfill は `events_page` を
  ページングして送信キューの空きを待って送る（backfill は lag にしない）。ライブは `try_send`、エージェントごとに送信済み seq 以下を捨てる。
  キュー満杯または broadcast の `Lagged` で `lagged` を 1 回（空きを待って）送り、その購読は終了する（クライアントは `agent.events` /
  `since_seq` 付き再購読で回復）。`next_seq` は最後に送った seq + 1（何も送っていないライブのみの購読では 1）。task は接続の
  writer が消えたとき、`unsubscribe`、接続終了時の `clear()` で終わる。購読 task は `subscribe` の応答をキューに入れた後に送信を
  始める（`Subscriptions::release`。クライアントが応答待ち中の通知を 256 件しか保持しないため）。
- 2026-11-25 (M1 Task 13): プロバイダ解決（`provider/resolve.rs`）: 設定のパス（相対パスや実行可能ファイルでなければ warn して利用不可。
  PATH 探索にはフォールバックしない）→ 無ければデーモンの `PATH` の絶対ディレクトリだけを探索（相対エントリは飛ばす）。
  `--version` は 5 秒で打ち切り、最初の「数字で始まり `.` を含むトークン」を版とする。版が取れなくても見つかったプロバイダは登録する
  （tested=false）。解決は bind（と chmod）の後・accept 開始前に Claude と Codex を並行で行い、続けて `recover_on_startup`（失敗は warn のみ）。
  （修正 1 で変更。下記。）
  終了時は accept 停止・接続 flush の後に `shutdown_all(5 秒)`、その後ソケット削除。サーバーテストは存在しない絶対パスを設定して
  ホストの claude/codex を実行しない。
- 2026-11-25 (M1 Task 13): `workspace.archive` は handler で先にその workspace の非 archived エージェントを archive してから
  workspace を archive する（Task 7 の TODO を解消。途中で workspace 側が失敗してもエージェントの archive は戻さない）。
- 2026-11-25 (M1 Task 13): CLI: `run` / `ls` / `show` / `send` / `interrupt` / `archive` / `resume` / `logs` はトップレベル
  （`commands/agent.rs`、clap の flatten）、`permit {ls|allow|deny}` は `commands/permit.rs`。`run` の title 省略時はプロンプト 1 行目の
  先頭 60 文字。`run --json` は 1 行目に Agent JSON、`--follow` なら続けて AgentEvent JSONL。自動承認 mode は stderr に `warning:` 行を
  常に出す。`--follow` は seq 0 から購読し idle/stopped/failed/archived で終了（idle だけ exit 0）。`lagged` を受けたら最後に表示した
  seq から再購読する。人間向けイベント行の形式は README。CLI テストは `tests/fixtures/scenarios/` の最小シナリオ（記録形状から手書き）を
  `--version` に自前で答えるラッパー（0700、`DGC_FAKE_TIMEOUT_MS=60000`）経由で偽プロバイダに再生させる。
- 2026-11-25 (M1 Task 13 修正 1): 起動順を lock → Store → bind・chmod → プロバイダ解決（並行、各 `VERSION_TIMEOUT` 5 秒）→
  `recover_on_startup` → accept 開始に変更（遅い/ハングする `--version` で自動起動のクライアントが待ち切れなくなるため）。解決中に
  接続したクライアントは listen backlog で待つ。hello の時間切れを防ぐ方法は「accept は解決後に始め、クライアントの `HELLO_TIMEOUT`
  を 15 秒に上げる」（クライアント側の hello タイマーは connect 直後に始まり、accept の時点を知り得ないため）。`SPAWN_WAIT` も 15 秒
  （Task 6 の「最大 5 秒再接続」を置き換え）。両定数と `VERSION_TIMEOUT` の doc に「VERSION_TIMEOUT + 起動の残りより十分大きいこと」を記載。
  パラメータ解析エラーの echo 上限を 200 → `ECHO_LIMIT`（64 文字）に統一（裁定どおり）。
- 2026-11-26 (M1 最終レビュー修正 1、ユーザー決定): `workspace.archive` は所有 worktree に未コミット/未追跡の変更、または
  記録した `base_ref` から到達できないコミット（worktree の HEAD と、削除対象のブランチ）があると INVALID_STATE で拒否する
  （理由に `uncommitted changes` / `N commit(s) not in base` を含む）。`WorkspaceArchiveParams.force`（serde 既定 false）と
  `dgc-next workspace archive --force` で従来どおり `worktree remove --force` と `branch -D` を行う。force なしは
  `git worktree remove <path>`（--force なし）と `git branch -d`（拒否されたらブランチを残す）。`--force` と `-D` は
  `discard_worktree` の中だけに置き、`if force` からしか呼ばない（構造テスト `destructive_git_flags_appear_only_in_the_force_path`）。
  handler は `check_archive` を先に行い、通ったときだけエージェントを archive する（拒否なら何も変えない）。
  `workspace.archive` の結果は `WorkspaceArchiveResult`（Workspace のフィールドを flatten し、`worktree_removed` と
  `branch_kept` を足す。既に archived なら両方 false）。人間向け出力は workspace 行に続けて `branch kept: NAME` /
  `worktree kept on disk: PATH`。作成時のロールバック（store 失敗）も安全な経路を使う。
  注: base からの到達で判定するため、ブランチを main へマージ済みでも base より先のコミットがあれば拒否される（`--force` が必要）。
- 2026-11-26 (M1 最終レビュー修正 2): `agent.events` のページは直列化した配列が `MAX_EVENTS_PAGE_BYTES`（768 KiB、
  `dgc-protocol`）を超える手前で切る（必ず 1 件は返す。保存行の長さ＝直列化長で数える）。このため `limit` 未満のページでも続きが
  あり得るので、`dgc-next logs` と購読の backfill は空ページまでページングする（backfill は符号化できないイベントでも cursor を進める）。
  1 イベントの本文は `MAX_EVENT_TEXT_BYTES`（256 KiB、JSON エスケープ後の長さで数える）以下: `dgc_protocol::chunk_text` で
  Claude の assistant テキスト（最後以外 `final_: false`）、Codex の集約メッセージ（`MAX_MESSAGE_BUFFER_BYTES` も 256 KiB、
  完了時の item 本文も分割）、`UserMessage`（初期プロンプトと send。同じ behavior で複数イベント）を分割する。
- 2026-11-26 (M1 最終レビュー修正 3): CLI の人間向け出力（イベント行、`permit ls`、`ls`/`show`、project/workspace 行、
  `daemon status`、`error:` 行、auto-approve 警告）は `output::escape_text`（`\n` は残す）/ `escape_line`（`\n` も `\\n`。1 行の
  欄で別の行を装えないように）で制御文字を `\r` `\t` `\x1b` `\u{9b}` に、双方向制御文字（U+200E/F、U+061C、U+202A–E、
  U+2066–9）を `\u{..}` にする（双方向制御は brief の範囲外だが、表示と承認内容のずれを防ぐ同じ目的のため含めた）。
  `truncate_summary` は切ったとき末尾に `…(truncated, N bytes total)` を付け、印を含めて 4 KiB 以内に収める。
- 2026-11-26 (M1 最終レビュー修正 4): Codex の `item/permissions/requestApproval` を `PermissionKind::Other` として中継する
  （要約は `permissions: network access, write <path>, <access> <entry> (reason: ...)`、`truncate_summary` で上限付き、表示は修正 3 の
  エスケープ）。応答はスキーマどおり Allow → `{permissions:<要求どおり>, scope:"turn"}`、AllowForSession → `scope:"session"`、
  Deny → `{permissions:{}, scope:"turn"}`（interrupt 時の自動拒否も同じ）。形は codex-cli 0.172.0 の
  `app-server generate-json-schema` 由来で実機記録なし（合成シナリオ 2 本）。`mcpServer/elicitation/request` は M1 では
  従来どおり -32601 で拒否し `Error` イベントを出す。
- 2026-11-26 (M1 最終レビュー修正 5): Codex の `thread/resume` は mode の有無に関わらず `approvalPolicy` / `sandbox` を送る
  （`--mode` なしは既定の `workspace-write` / `on-request`。保存された policy を黙って引き継がない）。記録由来の
  `scenarios/resume.jsonl` の `thread/resume` 期待行に両フィールドを足し、ヘッダに EDITED 注記を付けた。
- 2026-11-26 (M1 最終レビュー修正 6、ユーザー決定): interrupt はキューを捨てる。`agent.interrupt` と `interrupt_and_send`
  （`send --behavior interrupt`、および steer 非対応時のフォールバック。どちらもターンを中断するため同じ扱い）は、interrupt 成功後・
  新しいメッセージ送信前に `queue.json` を空で保存し、捨てた 1 件ごとに `EventKind::QueueDiscarded { text, behavior }` を記録する
  （本文は `UserMessage` と同じく 256 KiB ごとに分割。件数付きの 1 イベントにはしない）。人間向け表示は
  `[seq] queued message discarded: TEXT`。archive / shutdown / 失敗ではキューは従来どおり残る（resume で送られる）。
- 2026-11-26 (M1 最終レビュー修正 7): 所有 worktree の archive で project ディレクトリが存在しない（削除・移動）ときは git を
  実行せず記録だけ archive する（`--force` 不要、`tracing::warn` に workspace/project の id、結果は `worktree_removed: false`・
  `branch_kept: true`）。managed ディレクトリ下に残ったファイルは手動で消す（README に記載）。これで project も `project rm` できる。
- 2026-11-26 (M1 最終レビュー修正 1 の追加修正): 未コミット判定の `git status` に `--untracked-files=all --ignore-submodules=none`
  を付け、安全経路の `git worktree remove` を `-c status.showUntrackedFiles=all` 付きで実行する（git 内部の清浄性チェックの
  `git status` にも `-c` が伝わるため、判定を経ずに呼ばれても未追跡ファイルを消さない）。`status.showUntrackedFiles=no` の設定下で
  未追跡ファイルだけの worktree が消えた穴を塞ぐ。gitignore されたファイルは git 上「作業」ではないため force なしでも消える（README に記載）。
  コントローラ裁定: main へマージ済みでも base より先のコミットがあれば `--force` が必要（README に明記）。
- 2026-11-26 (M2 Task 1): `AgentManager` の EventLog ハンドルキャッシュ（`Shared::logs`）を `LogCache` にして上限を設けた。
  生きているエージェント（actor あり）のハンドルは常に保持し、非 live のエージェントは直近に使った最大 64 件
  （`MAX_IDLE_LOG_HANDLES`）まで。超過分は最も古いものから閉じ、archive 時はそのエージェントのハンドルを閉じる。
  他で使用中（`Arc::strong_count > 1`）のハンドルは追い出さない。`emit`（追記+broadcast）と `events_page`（読み出し）が
  同じログロックを使う不変条件は、追い出しが「誰も持っていないハンドルだけ」を `logs` ロック下で外すことで保たれる。
  テスト用に `AgentManager::open_log_handles()`（`#[doc(hidden)] pub`）を追加。
- 2026-11-26 (M2 Task 1): `EventKind::TurnStarted` を、ターンを始める `UserMessage` の直後に 1 回記録する（初期プロンプト、
  Idle からの送信、キュー先頭の送信（ターン完了時・resume 後）、interrupt_and_send）。steer（実行中ターンへの合流）では記録しない。
  長文でチャンク分割された `UserMessage` は最後のチャンクの後に 1 回。
- 2026-11-26 (M2 Task 2): 新依存なし。`tui/mod.rs` に `#![allow(dead_code)]`（Task 4 で外す）。`AppEvent`/`Effect`/`RequestTag`/`ConnectionState` は
  `tui/mod.rs`、`AppState` ほかは `tui::state`、`update` は `tui::update`、`KeyInput`/`LineEditor` は `tui::input`。
  `ConnectionState::Reconnecting` が `AppState` の初期接続状態。`RequestTag` は Send/Respond/CreateAgent/CreateWorkspace/Interrupt/Resume/Archive。
  設計判断: (1) 履歴読み込み中（選択直後・再接続・lagged 後）の生イベントは保留し、履歴完了（空ページ）後に適用する。
  seq だけで重複排除すると、先着の生イベントが古い履歴を隠すため。(2) 権限ダイアログは Tree フォーカス、または入力欄が空の Input
  フォーカスでだけ自動で開く（書きかけのメッセージの `a`/`d` が権限に答えないため）。Esc で閉じた権限は `dismissed` に入り自動では
  再表示されない（`p` で再表示）。(3) 選択エージェントが Snapshot/archive で変わったら、Input フォーカスは Tree に戻す。
  (4) 作成ダイアログは RpcDone まで開いたまま（`submitting` で二重送信防止、失敗はダイアログとステータスに表示）。成功したら
  結果の Agent/Workspace を木に挿入して選択する。(5) 送信失敗時は入力欄が空なら送ったテキストを戻す。(6) Ctrl-C はどのフォーカスでも終了
  （README のキー表に載せる）。(7) 未知エージェントのイベントによる `LoadSnapshot` は応答待ちの間は 1 回だけ（20 Tick で再試行可）。
  (8) フォーム内の移動は ↑↓、Tab は provider（ワークスペースは local/worktree）切替。
- 2026-11-26 (M2 Task 2 レビュー修正、コントローラ裁定): 上の (2)(3) を次で置き換える。
  (a) 権限ダイアログは Input フォーカス中・他のダイアログ表示中には決して自動で開かない。開くのは Tree フォーカスで、選択中
  エージェントに未 dismiss の権限があり、入力欄が空のときの自動と、Tree での明示的な `p`（入力欄が空でなくても開く）だけ。
  Input 中は `AppState::permission_hint()`（`⚠ permission waiting — Esc then p to review`）を入力欄タイトルとステータスに出す。
  (b) ダイアログが開く／権限が差し替わるたびに a/s/d を 3 Tick（M2 Task 4 で 2 から変更。開いた直後に Tick が来ても残り 2 Tick は
  250 ms の完全な周期なので 500 ms 以上）無視する（`Dialog::permission_armed()`、
  ダイアログに「keys enabled shortly」を表示）。Esc とナビゲーションは有効。
  Input の送信先は入力欄を開いた時点のエージェント（`input_target`）。そのエージェントが archive／snapshot で消えても Input
  フォーカスは維持し、「送信先なし」（`input_target_missing()`、送信は `select an agent first`、入力テキストは保持、ダイアログは開かない）。
  履歴読み込みに世代（generation）を導入: `Effect::LoadHistory` と `AppEvent::History` に `generation: u64` を追加し、現在の世代
  でないページは破棄する（選択 A→B→A、Lagged/Connected 中の再読み込みで古い連鎖が `last_seq` を進めて穴を作るのを防ぐ）。Task 4 の
  backend はページの `generation` を `LoadHistory` からそのまま返す。`agent.events` が失敗したら、空の `done: true` ページ
  （同じ generation）と `RpcDone{ request: RequestTag::LoadHistory{agent_id}, result: Err }` を返す（読み込み中のまま固まらず、
  ステータスに出る）。Snapshot は、要求中に届いたライブの権限イベント（追加・解決）を適用し直す（`permission_log`、要求から応答
  まで、または 20 Tick／切断まで）。
- 2026-11-26 (M2 Task 3): 新依存 `ratatui = { version = "0.30.2", default-features = false, features = ["crossterm_0_29"] }` と
  `crossterm = "0.29"` を `[workspace.dependencies]` と `crates/dgc-cli` に追加（バージョンはルートパッケージと同一。Cargo.lock は dgc-cli
  の依存 2 行のみ変化、新規クレートなし）。`tui::render::render(&AppState, &mut Frame)` は `AppState` だけを読む。
  設計判断: (1) レイアウトは 左ツリー（幅 30%・18〜40 桁、端末幅 < 50 なら 16 桁で、狭いときはプロバイダ名を省き名前を `…` で切る。
  `[auto]` は必ず残す）/ 右上ストリーム / 右下入力欄（権限ヒント表示中は 4 行）/ 最下行ステータス。ダイアログは右ペイン中央に重ねる。
  (2) エスケープ: `Row.label`・ストリーム行・`Status.error`・`Disconnected.reason`・フォーム `error`・`ConfirmArchive.title` は state 側で
  済んでおり二重にかけない。render 側でかけるのは、ストリーム見出しとダイアログ見出しのエージェント名（`escape_line`）、
  権限の `summary`（`escape_text`、改行は行区切りとして保持）、入力欄・フォームの編集テキスト（`escape_line`）。`PendingPermission.raw` は
  表示しない（利用者が答える対象は summary。raw を出すとさらに長大な未整形テキストを表示することになる）。
  (3) 権限ダイアログは、選択中でないエージェントの要求でも「エージェント短縮 id・provider・title」、kind、summary 全文を折り返して表示し、
  選択中でなければ黄色で `(not the selected agent)` を出す。（レビュー修正で置き換え。下の 2026-11-26 M2 Task 3 レビュー修正を参照）
  (4) `!dialog.permission_armed()` の間は `keys enabled shortly` と、淡色（DIM）の `[a]llow [s]ession [d]eny` を出す。armed で通常表示。
  (5) Input フォーカスで権限待ちなら `permission_hint()` を入力欄の最初の行に黒地・黄背景で、ステータスバーにも出す。
  `input_target_missing()` のとき入力欄タイトルに赤字で `no target — select an agent`。
  (6) `output::kind_name` を `pub` にした（権限ダイアログの kind 表示に再利用）。新規ファイル `render.rs`（レビュー修正後は幾何・折り返しを `tui/layout.rs` に分離）。
- 2026-11-26 (M2 Task 3 レビュー修正、コントローラ裁定): 「権限の確認画面は承認する内容をそのまま見せる」を守るため次を変更。
  (a) 長い summary の中央を隠す head/tail 表示と、誤った `permit ls` の「全文」案内を廃止（`permit ls` も同じ 4 KiB に切られた文字列を出す）。
  summary は常に全体を折り返して持ち、スクロールで読む（↑↓ 1 行、PgUp/PgDn 1 ページ、Home/End）。
  (b) 配置計算を純粋関数 `tui::layout::permission_layout(size, summary)` に一本化し、描画（`render`）と a/s の判定（`update`）が同じ結果を使う。
  ヘッダ（3 行: エージェント・選択外の注記・kind）とフッタ（armed ヒント 1 行、スクロール表示、短縮警告、凡例）を先に確保し、残りが summary の
  表示行数。確保量は armed/スクロール状態に依存しない。1 行も取れなければ `too_small`（超過扱い）で、`window too small — enlarge or [d]eny` と凡例だけを出す。
  (c) `Dialog::Permission` に `scroll` / `seen_rows` / `seen_end` を追加。`a`/`s` は armed かつ `seen_end` のときだけ受け付け、`d`（armed が必要）と
  Esc は常に使える。`seen_end` は summary の全行が（上からのスクロールで連続して）画面に出たときだけ真。裁定の文言（「最後の行が一度見えた」）より
  厳しくした: End/Home で末尾へ跳ぶと中間の行が一度も見えないまま許可できてしまい、中間に細工したコマンドを隠せるため。そのため End だけでは
  a/s は有効にならず、上から PgDn/↓ で読み進める（末尾から PgUp で戻って先頭側の既読範囲に繋ぐ読み方は数えない）。収まる場合は即 true。
  端末サイズが変わる（`Resize`）と折り返しが変わるので先頭から読み直し（収まるようになれば即 true）。表示中は
  `rows X–Y of N — scroll to the end to enable [a]/[s]`、読了後は `rows X–Y of N`、読了までは a/s の凡例を淡色にする。
  (d) 折り返しの継続行（要求の改行ではなく幅で折れた行）には淡色の `↪` を左端 1 桁に付ける（シェルでは改行がコマンド区切りのため）。
  全行に 1 桁のガターを取るため本文幅は dialog 内幅 - 1。
  (e) ヘッダのエージェント行は 1 行に切る（id・provider が先頭、長い title は `…`）。
  (f) 文字幅は grapheme 単位（ratatui の `styled_graphemes` と `Span::width`）で測る。char 単位の合計では `⚠\u{fe0f}`（2 桁）等が 1 桁と数えられて
  行末で最後の grapheme が描画されずに消えた。折り返し・切り詰め・末尾取りの全部が同じ関数群（`tui/layout.rs`）を使う。
  (g) 既知の制限（プラン水準の裁定）: プロトコルは summary を 4 KiB で切る（`…(truncated, N bytes total)`）。切られた要求には赤字で
  `this request was shortened by dgc — the full command is not shown` を出す。a/s は読了後に使える。完全なコマンドは表示できない。
  (h) 契約（Task 4 へ）: `permission_layout` は `AppState.size` を使うので、ランタイムは起動直後に実端末サイズの `AppEvent::Resize` を 1 回送り、
  以後のリサイズごとに送ること（既定の 80x24 のままだと、描画側の幅と a/s 判定の幅がずれる）。描画は実際のフレームサイズで配置する。
- 2026-11-26 (M2 Task 3 レビュー修正 2、コントローラ裁定): 権限ダイアログが「描かれていない文字を承認させる」経路を塞ぐ。
  (i) 幅は ratatui が描画に使う `CellWidth::cell_width()`（半角濁点・半濁点 U+FF9E/U+FF9F を 1 桁と数える）で grapheme 単位に測る
  （`unicode-width` との差で、行が収まると判断したのに ratatui が行を途中で切ることがあった）。
  (ii) `permission_layout` は「どの行も 1 桁のガター + 本文が内幅に収まる」ことを保証できなければ `too_small`（a/s 無効、`d` は有効）にする。
  本文幅は `内幅 - 1`（以前の `.max(1)` を廃止）。内幅が凡例の最長項目（`[Esc] close`）以下のときも `too_small`。端末 19〜20 桁（右ペイン 3〜4 桁）で
  何も描かれないのに a が通る経路と、2 桁幅の CJK が落ちる経路を閉じる。
  (iii) summary 中の `↪`（U+21AA）は `\u{21aa}` にエスケープする。本物の行頭の `↪` が折り返しの継続行に見えないようにする（ガターの `↪` だけが折り返しを意味する）。
  (iv) ダイアログの幅の上限（72）と内側の高さは `permission_layout` の値を描画が使う（二重定義を除去）。

- 2026-11-26 (M2 Task 4): 新依存なし（`dgc-client` の tokio に既存 crate の feature `macros` を追加）。
  (1) `tui::backend::Backend::start(paths, exe)` は 1 タスクで RPC 接続と全エージェント購読接続を持つ。Effect は RPC 接続で順に実行
  （`LoadSnapshot` = project.list + workspace.list + agent.list{include_archived:false} + permission.list、`LoadHistory` = agent.events
  を 1 ページだけ取り `done = ページが空`、次のページは `update` が要求する。generation は Effect からそのまま返す。失敗は空の done ページ +
  `RpcDone{LoadHistory, Err}`）。どちらかの接続が切れたら `Disconnected` を 1 回、1 秒ごとに再接続（購読も張り直してから）して `Connected`。
  切断中の `Call`/`LoadHistory` はすぐ失敗を返す（再接続後に古い操作を実行しない）。`connect_or_spawn` は最初の 1 回だけで、以後は
  `connect` のみ（ユーザーの `daemon stop` を TUI が覆さない）。R キーでの再起動は入れず、理由文に「`dgc-next daemon start` starts it」を出す。
  (2) インターフェースの変更: Effect の送信側は `mpsc::Sender` ではなく `mpsc::UnboundedSender`（UI 側が送信で待たないため。UI→backend
  と backend→UI が両方満杯で止まる経路をなくす。イベント側は容量 256 の有界のままで、溢れたら購読がデーモン側で lagged になる）。
  (3) 購読のデコードできない event は lagged と同じ扱い（再購読と再読込）。`Resubscribe` は古い購読タスクを abort して新しい接続で購読する。
  `dgc-client` の購読タスクは受信側が落ちたらすぐ接続を閉じるよう修正（以前は次の通知が来るまで残り、lagged 後は通知が来ないので
  接続が漏れていた）。
  (4) `tui::Runtime<B: ratatui Backend, U>` が状態・端末・Effect 送信を持ち、最初に実サイズの `Resize` を `update` に渡す。各イベントの前に
  `terminal.size()` と `state.size` を比べ、違えば `Resize` を先に渡す。描画したフレームの大きさが `state.size` と違えば `Resize` を渡して描き直す。
  デーモンイベントは最大 64 件まとめて処理してから 1 回描画。Tick は `TICK = 250 ms`、`MissedTickBehavior::Delay`。
  `PERMISSION_ARM_TICKS` を 3 に上げた（上の Task 2 レビュー修正 (b)）。
  (5) `tui::run`: 標準出力が端末でなければ `the TUI needs a terminal`。raw mode 直後に Drop ガード、パニックフック（復元してから既存フック）、
  代替画面、マウスなし。SIGTERM/SIGHUP/SIGINT でも通常終了経路で復元。入力は専用スレッドが `crossterm::event::poll(100 ms)` + `read` し、
  チャネルが閉じたら終わる（join しない）。tracing subscriber は入れない。終了してもデーモンとエージェントは止めない。
  (6) `dgc-next tui` と引数なしの `dgc-next` で起動。`--json` 付きは `the TUI has no JSON mode`。
  (7) テスト構成: dgc-cli はライブラリを持たないので `tests/tui_backend.rs` は `#[path]` で `src/output.rs` と `src/tui/mod.rs` を取り込む
  （そのため tui/output の単体テストがこのテストバイナリでも走る）。偽プロバイダのラッパー生成（`fake_provider`/`scenario`/`write_wrapper`）は
  `tests/common` に移した。テストの `exe` は `DGC_STATE_ROOT` を固定する `dgc-next` のラッパーで、spawn されたデーモンも一時ディレクトリに置く。
- 2026-11-26 (M2 Task 4 レビュー修正、コントローラ裁定): (a) Snapshot が読めない（エラー応答、結果がデコードできない。例: 版の違う古いデーモンが
  `permission.list` を知らない）ときは接続断として扱う: `Disconnected{reason: "cannot load the snapshot: …"}`（update がエスケープ）を出して
  1 秒ごとに再接続・再読込する。`RequestTag::LoadSnapshot` を足してステータスのエラーに出す案は採らなかった（エラー表示は 10 Tick で消え、
  空のツリーが「Connected」のまま残るため）。直後の再接続で `Connected` が一瞬出るが、同じイベントのまとまりで処理されるので表示は理由付きの切断のまま。
  (b) 端末サイズが変わる `Resize`（同じサイズなら何もしない）で権限ダイアログを再び 3 Tick 無効にする（`AppState::rearm_permission`）。
  大きくなった直後は、まだ描画していない配置で `seen_end` が真になり得て、リサイズ前に打った `a` が通ってしまうため。
  (c) RPC 呼び出し（`subscribe` を含む）は 1 回ごとに 15 s（`backend::CALL_TIMEOUT`）で打ち切る。超えたら待っていた要求は `RpcDone Err`
  （`the daemon did not answer within 15 s`）になり、接続断（同じ理由の `Disconnected`）→ 再接続。遅れた応答が次の要求の応答と取り違えられないよう、
  接続は使い続けない。テスト用に `Backend::start_with_timeout(paths, exe, timeout)`。dgc-cli の dev-dependencies に tokio の `net`/`io-util`
  feature を追加（テストの偽デーモン用。新 crate なし、Cargo.lock 変化なし）。
- 2026-11-26 (M2 最終レビュー修正 1): 接続が `serve` 中に失われた（snapshot が読めない、呼び出し失敗、購読が閉じた）後も、`Disconnected` を
  出してから `RETRY_INTERVAL`（1 s）待ってから再接続する（待つ間も Effect は即失敗で答え、UI が閉じれば終わる）。以前は即再接続しており、
  hello には答えるが list 呼び出しに失敗するデーモンとは 2 s で 7000 回以上接続し直していた。
- 2026-11-26 (M2 最終レビュー修正 2、コントローラ裁定): bracketed paste を有効にする（`run` の `enter_screen` で `EnableBracketedPaste`、
  `restore_terminal` の `leave_screen` で `DisableBracketedPaste`。Drop ガード・パニックフック・シグナル終了のどの経路も `restore_terminal` を通る）。
  `TermEvent::Paste(String)` / `AppEvent::Paste(String)` を追加。貼り付けはフォーカス中のテキスト欄（入力欄、またはフォームの編集中の欄）だけに
  1 行として入る（`LineEditor::paste`: `\r\n`・`\n`・`\r`・`\t` はそれぞれ空白 1 個、他の制御文字は捨てる）。ツリー、権限ダイアログ、archive 確認、
  プロバイダ／isolation の選択欄では無視する（貼り付けがキーとして働く経路はない）。以前は貼り付けがキー入力として再生され、複数行は 1 行ずつ
  `agent.send`、タブで送信モードが変わり、ツリーでは `x`/`q`/`A`…`y` が実行されていた。
- 2026-11-26 (M2 最終レビュー修正 3): `agent.send` の成功応答の `outcome`（`SendOutcome`）をステータスバーに出す: `queued — delivered when the turn ends` /
  `sent` / `steered` / `interrupted and sent`（`Status.notice`、アクセント色）。エラーと同じく 10 Tick で消え、エラーが出ると置き換わり、次の成功で消える
  （`clear_error` が両方を消す）。デコードできない outcome は何も出さない。実行中のエージェントへの queue 送信が受理されたか分からず再送して重複する問題への対処。
- 2026-11-26 (M2 最終レビュー修正 4、コントローラ裁定): 接続中は snapshot 要求が無い状態で 20 Tick（5 s、`SNAPSHOT_REFRESH_TICKS`）ごとに
  `LoadSnapshot` を要求する（要求中は数えない。要求すると数え直し。切断中は数えず、切断でリセット）。別のクライアントが追加・archive した
  プロジェクト／ワークスペースはライブイベントが無く、以前は Connected/Lagged/未知のエージェントのときしか読み直さなかった。ツリーで `R`
  （Shift-r）は今すぐ要求する（要求中なら何もしない。未接続なら `not connected to the daemon`）。プロジェクトが無いときツリー枠に
  `no projects — add one with: dgc-next project add <path>` を出す。ステータスバーのキー案内に `R refresh`。
  定期 snapshot は通常の snapshot と同じ処理を通る: 開いている権限ダイアログの arming（`ticks_until_armed`）・scroll・seen_rows・seen_end は
  変えない（テスト `a_periodic_snapshot_leaves_an_open_dialog_as_it_was`）。要求中のライブの権限イベントは従来どおり `permission_log` で再適用される。
  副次効果: 保留していた「重なった snapshot（Connected と Lagged の 2 つが飛んでいて、1 つ目の応答の後に届いた権限を、それより前に読まれた
  2 つ目の応答が消す）」は、次の定期 snapshot（5 s 以内）で権限が戻ることで解消する（テスト
  `the_periodic_snapshot_brings_back_a_permission_an_overlapping_snapshot_erased`。戻ったダイアログは改めて 3 Tick 無効）。
- 2026-11-26 (M2 最終レビュー修正 5、コントローラ裁定): RPC の打ち切りを呼び出しごとに分ける（`backend::CallTimeouts{read, mutating}`、
  既定 `CALL_TIMEOUTS` = 読み取り 15 s / 変更 90 s）。変更系は `agent.send` / `agent.create` / `agent.interrupt` / `agent.resume` / `agent.archive` /
  `permission.respond` / `workspace.create` / `workspace.archive`（`backend::is_mutating`）、それ以外（snapshot の 4 つの list、`agent.events`、
  `subscribe`）は 15 s。デーモン側の上限（Claude の control 20 s、プロバイダ呼び出し 30 s、git 30 s）より短い 15 s で健全な変更呼び出しを
  切断扱いにし、再送で二重配送・worktree 再作成の失敗を招いていた。テスト用の `Backend::start_with_timeout(paths, exe, timeout)` は
  `start_with_timeouts(paths, exe, CallTimeouts)` に置き換え（上の M2 Task 4 レビュー修正 (c) の 15 s は読み取りのみに変更）。
- 2026-11-26 (M2 最終レビュー修正 6、コントローラ裁定): `agent.create` の成功は、送信したフォーム（`submitting` 中の NewAgent）がまだ開いている
  ときだけそれを閉じて新しいエージェントを選択する。Esc で閉じた後なら、ツリーに追加するだけでカーソルは動かさない（以前は選択が新しい
  エージェントに飛び、利用者の `x`/`r`/`A` がそちらに当たった）。その間に開いた別のフォーム（submitting でない）は閉じない。
  同じ扱いを `workspace.create` にも適用した（ブリーフは agent のみ。カーソルが飛ぶと次の `n` が意図しないワークスペースに作るため、同じ誤対象の類）。
- 2026-11-26 (M3 最終レビュー修正、コントローラ裁定): 7 項目を修正。(1) CLI テストは `dgc-daemon` の `dgc-fake-provider`（裁定 R3、
  `dgc` の隣のバイナリ）を使う。`-p dgc-cli` や `--test` 指定ではビルドされず、クリーンビルドでは "dgc-fake-provider is missing" で落ち、
  古い target では古い偽プロバイダが黙って使われる。workflow.md の CLI 行を「先に `cargo build --locked -p dgc-daemon --bin
  dgc-fake-provider`、または `bash scripts/verify.sh test <name>`（ワークスペース全体をビルド）」に変え、理由を明記。テストの panic
  メッセージにもビルドコマンドを書いた。AGENTS.md と README の開発者向け節に同じ落とし穴はなかった（README は verify.sh のみ）。
  (2) `verify.sh macos` は `MACOS_FILTERS` をやめて `cargo test --locked --workspace` 全体を実行する（0 件拒否は維持）。フィルタでは
  store の権限・symlink、flock、`--test process` の大半、`no_tcp_listener`、`second_daemon_is_refused`、`foreground_run_stops_on_sigterm`、
  `run_detach…`、ワークスペースの symlink/パス安全性（macOS では `/var` → `/private/var`）が実行されなかった。上の Task 1 の
  フィルタ決定を置き換える。workflow.md・AGENTS.md の説明も合わせた。CI の macOS ジョブは `bash scripts/verify.sh macos` のまま。
  (3) `check-sensitive-logging.py` の対象を `crates/*/src` 全体（glob で発見するので新 crate も入る）に広げた（41 ファイル、既存コードに
  誤検出なし）。`EXPECTED_CRATES`（protocol/daemon/client/cli）のどれかの `src` がなければ失敗（全部ないときだけでなく）。上の Task 1 の
  対象範囲の決定を置き換える。AGENTS.md・architecture.md・workflow.md を更新。(4) README の権限ダイアログの無効時間を "about 0.75 s" から
  "0.5-0.75 s" に。(5) README の保存先を AGENTS.md と同じ記述（`events.jsonl`、`queue.json`、エージェント記録のタイトル）に。
  (6) README 冒頭の安全性の要約に、interrupt/デーモン停止での要求のキャンセル（deny/cancel）と、`--mode` なしでは provider の既定モードが
  確認なしに動く範囲を決めることを追記し、Security properties and limits へリンク。(7) 上記の保留項目（M0 の rust-version）を解決済みにした。

## 検証記録

実行したコマンド、結果、環境で実行できなかったチェックを日付付きで追記する。

- 2026-12-26 PR #210 後の追加実機確認。Linux x86_64、`develop` の `a8ac253`、Rust 1.99.0 で `cargo build --release --locked -p dgc-cli`。Claude Code 2.1.358（haiku、manual）と codex-cli 0.180.0（gpt-6-luna、untrusted または workspace-write）。専用の `DGC_STATE_ROOT` と一時 Git リポジトリを使用。`daemon status` で両方とも tested。試験中に承認要求への許可は出していない。以下の中継試験では実 CLI の出力内容は変更せず、試験入力・起動条件・通知の配送順を個別に制御。
  - Claude の初回入力 UUID を中継で変更し、初期化直後に `send --behavior interrupt`。中断結果が変更後の ID を返し、置換を拒否（1）。入力記録は1件、`turn_completed` は unknown が1件、`wait` は5、`attention` は needs_review。別試験で中断完了後に旧 ID の入力を置換入力の直前に再投入すると、結果は新 ID のみ。旧ターンは interrupted、新ターンは succeeded（0）。
  - Claude への初回入力の約130 ms 後に中継から別々の UUID を持つ試験入力2件を続けて投入すると、実際の `result.user_message_uuids` に2件が入った。dgc 側で後続2件をキューに入れた試験では最初の成功後、次のターンで結合結果を受信。unknown、`wait` は5、needs_review。dgc からの送信は計2件で止まり、最後の1件はキューに残った。通常の中断・置換で旧新 ID が自然に結合・誤対応した事例は未観測。
  - Codex で承認待ち中（`wait` は4）に中継から直接 `turn/interrupt`。承認への応答前に同じスレッド・要求 ID の `serverRequest/resolved` を観測。中継で配送順を変えない試験では `turn/completed` が先。別試験で完了通知の配送のみ2秒遅らせると、running の間に承認は cancelled が1件、`permit ls` と `attention` は空。旧 ID の `permit deny` は拒否（1）、完了後の `wait` は6、ファイル作成なし。中断なしでは約16.6秒間保留を維持し、明示的に拒否。ターン継続中の自発的な取り下げは未観測。
  - Codex の `run --mcp` で必須設定を維持し、試験用に dgc MCP 起動先だけを `/usr/bin/false` に変更。`thread/start` が必須 MCP 起動エラー（-32603）を返し、`turn/start` なし。`wait` は3、`attention` は failed。
  - 両 CLI で承認待ち中に各1,200件を `send` でキューに入れ、`interrupt`。破棄した全件の順序と本文が送信キューと一致。追加送信・ファイル作成なし。`events_max_bytes = 1150000` で旧世代は各910件、合計各1,211件（約1.53 MB）。デーモン再起動後は既存の全件を保持し各1,212件。
  - 初回は検査側の末尾の期待値に誤りがあり、連番で比較するよう修正して両 CLI で再実行した。再起動前後とも連番に欠落なし。世代境界と末尾を含む各5地点の `logs --since`、`logs --tail 20` は全件取得の該当範囲と一致。元ターンの `wait` は6、`attention` は空、`status --storage` の agent 合計は履歴サイズ以上。
  - Codex の制限付きネットワーク設定で予約ドメイン `dgc-check.invalid` 宛ての HTTP / HTTPS の HEAD を試行。手動審査を明示してもプロキシが403を返し、`networkApprovalContext` 付きの承認は未確認。実験機能を有効にした既定モードと Plan モードの両方で `item/tool/requestUserInput` は観測できず。macOS 実機は利用不可。

- 2026-12-26 PR #209 の実機確認。Linux x86_64、`develop` の `9d96b4b`、Rust 1.99.0 で `cargo build --release --locked -p dgc-cli`、プロトコル10。Claude Code 2.1.358 と codex-cli 0.180.0。毎回専用の `DGC_STATE_ROOT` と使い捨ての Git リポジトリを使用。通常起動は Claude `haiku` / manual、Codex `gpt-6-luna` / untrusted。Run は各プロバイダーの既定モデル。自動承認なし。
  - 両方で `run --file`（ファイルまたは標準入力）と `send --file - --follow` の応答を区別し、別々のターンで `wait` が成功（0）。`logs --since` / `--tail` が全件取得の該当部分と一致。状態・作業場所の絞り込み、`status --storage`、`resume --all --dry-run` 後の停止維持を確認。
  - 一時ファイルへの書き込み要求で `wait` は承認待ち（4）。`attention` と TUI の `!` に表示。両 CLI ともセッション許可のない要求で TUI の `s` は非表示・無効、`permit allow --session` は理由付きで拒否（1）し、同じ要求が保留された。明示的に拒否し、対象ファイルがないことを確認。Claude は拒否後に応答しターン成功、Codex は中断（6）。Codex の拒否後、要求 ID が一致する `serverRequest/resolved` をターン終了前に観測。
  - Claude の承認待ち中に `daemon stop --drain 1s` は124で終了しデーモンと要求を維持。別の承認待ちで18件をキューに入れて中断すると全件破棄、追加送信0件、`wait` は6、`attention` は空。開始直後の置換では旧入力の中断と新入力の成功を別々に記録。2秒待つ入力フックを付けた場合も同様。実 CLI の中断応答の後、検証用の中継で後続出力の配送だけを1.5秒遅延させると、置換送信は拒否され、入力記録は元の1件のみ。`wait` は要確認（5）、`attention` も `needs_review`。
  - 一時リポジトリのブランチ名の競合で Claude Run の作業場所作成を失敗させ（3）、競合解消とベース更新、デーモン再起動後に再試行。開始時のコミットを維持し元の失敗記録も保持。両 Run で `runs wait` の試行 ID と成功・停止確認、一覧の絞り込み、`workspace archive --dry-run --into` 後の作業場所の保持を確認。再起動後、双方とも元のセッション ID で追加のターンに成功し、元の試行は不変。再開枠を表示し、エージェントのアーカイブで占有数は0に戻った。アイドル時の停止待ちも成功。
  - Codex Run のツール実行を含む初回ターンは最終呼び出し23,000に対し累積45,881トークン（入力45,826、出力55）。ターン使用量と `diff` の集計が累積値に一致。再開直後は比較の基準がなく、ターン使用量は空。
  - 許可・中断の実機確認では標準出力の中継で通知の種類、件数、ID の一致有無等を観測。1.5秒の遅延は試験で付与した条件。未確認は Codex の管理ネットワーク要求、応答前の自発的な取り下げ、Claude が旧新の入力 ID を結合・誤対応した実例、今回の各 CLI での大規模履歴と macOS 実機。この実機確認時点では両 CLI とも旧基準で `untested` と表示された。
  - 判定更新後にリリース版の一時デーモンで実 CLI のバージョンを再取得し、`dgc daemon status` の通常表示と JSON で両方とも `tested` を確認。旧版（Claude Code 2.1.346、codex-cli 0.173.0）も `untested` として検出できることを偽 CLI で確認。Rust 1.99.0 で `bash scripts/verify.sh test` の status_lists_provider_versions 2件、provider::resolve 4件、respond_rejects_message_for_codex 1件、`rust`（整形、Clippy、1,133件成功・補助3件対象外）と `guidance`（ガイド・ログ検査、Python 40件）成功。

- 2026-12-15 WP3 Task 6 実機確認（統括者、Claude Code 2.1.347、`--model haiku` の 3 セッション、一時状態ルートと使い捨てリポジトリ、プロトコル 7 のデバッグ版）。
  - **CLI の質問:** `--mode` なしで起動した Claude の引数に `--permission-mode manual` が入った。`permit show` で 2 問（単一選択と複数選択）を表示した。`permit allow` は `this request is a question; answer it with dgc permit answer` で失敗した。大文字小文字の違うラベル（`blue`）は `select unique labels from the question's options` で拒否され、要求は残った。`permit answer --choice 1=Blue --choice 2=Mushrooms --choice 2=Olives` の回答がエージェントに届き、そのまま返答された。
  - **TUI の質問:** 回答前の Enter は無視された。数字キー、Tab、Space で選び、`o` で入力した「その他」の文字列（`a` を含む）は承認にならず、Enter で送信した回答（自由入力を含む）がエージェントに届いた。
  - **計画:** `--mode plan` で計画ファイルを書いた後の `ExitPlanMode` を、TUI で計画ファイルのパスと全文を表示して確認し、`m` の理由付きで却下した。理由は `tool error` としてエージェントに届き、計画を直した 2 回目の要求では `permit show` に修正後の全文が表示された。2 回目は `permit deny --message` で却下し、`hello.txt` は作成されなかった。
  - 確認後にエージェントをアーカイブし、デーモン、tmux、一時ディレクトリを片付けた。プロセスは残っていない。
- 2026-12-15 WP3 独立レビュー対応（Linux、Rust 1.99.0）。`bash scripts/verify.sh test tui::` 328 件、`test permit_` 9 件、`test recorded_2_1_347` 2 件が成功。D3、D4、C1、T2〜T7 の 9 変更を個別に適用し、対応テストの失敗を確認して戻した。最終検証の `rust` は 1043 件成功、`guidance`、`tui-deps`、`msrv` も成功。通知ダイアログを偽プロバイダで再現し、`tmux capture-pane` で保存した。実プロバイダによる確認は上の Task 6 実機確認を参照。
- 2026-12-15 WP3 再レビュー対応（Linux、Rust 1.99.0）。理由欄からの拒否後に残ったキーが流れる問題、未構造化の質問・計画データの欠落、POSIX シェルの引用を修正前のテストで再現した。「その他」を数字で置き換えた場合と再保存した場合の再読リセットを個別に無効化し、対応する 2 テストがそれぞれ失敗することを確認して戻した。`bash scripts/verify.sh test tui::` 338 件、`test question_relay` 17 件、`test permit_` 10 件、`rust`（fmt・Clippy・1054 件）、`guidance`（ログ検査を含む）、`tui-deps`、`msrv` が成功。偽プロバイダと一時状態ルートで拒否直後の通知を `tmux capture-pane` に保存し、続けて入力しても次の要求が保留され、Esc で開くことを確認した。
- 2026-12-15 WP3 最終確認 m1（Linux、Rust 1.99.0）。理由付き拒否の応答が失敗した後に、次の要求へのセッション許可やツリーの割り込み・送信が発生することを修正前に再現した。ブロードキャストなしの `NOT_FOUND` も失敗し、修正後は 4 テストすべて成功。送信中フラグを解除しない変異 Mc で対応テストが失敗することを確認して戻した。`bash scripts/verify.sh test failed_permission_reply` は 8 件、`test cancelled_question_shows_resolved_notice` は 1 件、`rust` は 1062 件、`guidance`、`tui-deps`、`msrv` が成功。一時デーモンと偽プロバイダで `NOT_FOUND` を再現し、Esc まで次の要求が保留される画面を `tmux capture-pane` に保存した。

- 2026-12-15 WP3 Task 2〜5 と Task 6 の文書確認（Linux、Rust 1.99.0）。
  - TDD の実装後は `bash scripts/verify.sh test claude_` が 52 件、`test question_relay` が 14 件、`test permit_` が 7 件、`test tui::` が 306 件、`test cancelled_question_closes_dialog` が 1 件成功。質問の無効な形式、長い計画、回答中のキャンセル、Codex の回答と理由の拒否を偽プロバイダで確認した。
  - 最終検証は `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt・警告なしの Clippy・Rust 1013 件成功、失敗 0、ignored 3）、`guidance`（ガイド、機微情報ログ検査、Python 40 件）、`tui-deps`、`msrv`（Rust 1.94.0 の locked check）が成功。実プロバイダのない `PATH` でも `test question_relay` と `test permit_` の成功を再確認した。
  - 一時 `DGC_STATE_ROOT` と偽プロバイダで `dgc tui` を起動し、`tmux capture-pane` により `wp3-question-dialog.txt`（複数選択とその他入力欄）と `wp3-plan-dialog.txt`（計画ファイルのパスと本文）を取得した。撮影用の tmux サーバー、デーモン、偽プロバイダを停止した。
  - 実モデルの応答は未検証。序盤の既存テストは選択していない側の実 CLI に `--version` を問い合わせる起動経路を通ったため、後半は実 CLI を `PATH` から外した。Task 6 の実プロバイダによる確認は統括者が行う。macOS の動作確認は未実施。

- 2026-12-14 WP2 最終確認（Linux、Rust 1.99.0）。独立レビュー 3 回目で重要な指摘なし。レビュアーの `foreign2.sh` を修正済みのデバッグ版で再実行し、別状態ルートのデーモン B が A の世代 cgroup に残り、A の SIGKILL と再起動の後に終了した（`alive=no`）。`bypass.sh` では後継が記録済みの旧 cgroup の外へ移り、脱出したプロセスが終了した。実行後にプロセスと `dgc-*` cgroup は残らなかった。`bash scripts/verify.sh rust`（fmt・Clippy・969 件）、`guidance`、`tui-deps`、`msrv` が成功。軽微な指摘のうち、世代ファイルの削除・破損時の扱いと、凍結できない混在 cgroup の扱いを README に記載し、配線テストの不足を improvements の低に記録した。macOS と実プロバイダでの実行は未実施。

- 2026-12-14 WP2 再レビューの Linux 実地確認。
  - 端末の cgroup 配下に一時的な世代名の cgroup を作り、そこへ移したシェルで `cargo test --locked -p dgc-cli --test daemon_cli`。32 件成功、失敗 0、残存する世代 cgroup 0。シェルを戻して試験用 cgroup を削除した。
  - `forkrace.sh` の隔離コピーを修正版で 3 回実行。各回とも停止後のリーダーとグループメンバーは 0、残留記録も 0。`unitname.sh` の隔離コピーは `dgc-reviewtest-…scope` 内で `containment: cgroup`、停止後に試験用 scope は残らなかった。
  - Linux 7.3.8-1-cachyos-bore の一時 cgroup を凍結し、専用の `sleep` に SIGKILL。凍結を解除する前に終了コード -9、`frozen 1`、`populated 0` を確認。試験コードと cgroup を削除した。
  - `foreign2.sh` と `bypass.sh` は未実行。専用の統合テストで、未記録の包囲 cgroup に後継デーモンと子が残り、包囲 cgroup の停止で双方が終了すること、記録済みの旧 cgroup からは移動して回収することを確認した。
  - `bash scripts/verify.sh test cgroup` は 22 件成功、`bash scripts/verify.sh test generation::tests` は 8 件成功。旧方針での外側 cgroup の参照、名前判定、旧ブート時刻、圧縮失敗時の即時再試行、グループシグナル判定、凍結解除順、パイプの EMFILE は修正前に各 1 件失敗し、修正後に通過した。
  - 隔離したソースに `runmut2.sh` の対応する変異を適用した。凍結確認の省略、未確認 PID がいても一括停止、凍結解除の省略、実 UID のみの比較、世代からの移動無し、未記録 cgroup の誤分類の再導入、Linux グループのシグナル無し、常に clean、繰越無し、ブート照合無し、稼働中デーモンの照合無しの 11 件をすべて検出した。
  - 通常の `bash scripts/verify.sh rust` と `DGC_SUPERVISED=1 cargo test --locked --workspace` はともに 969 件成功、失敗 0、ignored 3。`cargo fmt --all`、`bash scripts/verify.sh guidance`（ガイド・ログ検査と Python 40 件）、`bash scripts/verify.sh tui-deps`、`bash scripts/verify.sh msrv`（Rust 1.94.0）、`git diff --check` も成功。
  - stable 1.100.1 と `RUSTC_BOOTSTRAP=1 cargo check --locked -Zbuild-std --workspace --all-targets --target <ターゲット>` で `aarch64-apple-darwin` と `x86_64-unknown-freebsd` が警告なしで成功。macOS は同条件の `cargo clippy … -- -D warnings` も成功。両 OS での実行は未検証。
  - `pgrep -af 'dgc daemon run|dgc-fake-provider|sleep 3'` と cgroup の `find` は出力なし。`systemctl --user list-units 'dgc-*'` は 0 件。

- 2026-12-14 WP2 独立レビューの Linux 収容対応。
  - `bash scripts/verify.sh test cgroup` が 14 件成功。移動先の選択、移動拒否、実 UID・実効 UID、資格情報の混在、ピアの cgroup を読めない場合の判定は修正前の方針で各 1 件失敗した。専用デーモンを旧 cgroup 内で起動した統合テストで、移動後に `setsid` の子と旧 cgroup が消えることを確認した。
  - 変更を一時的に外したテストでは、`generation_cleanup_failure_does_not_write_clean`、`startup_stops_previous_generation_process_groups`、`cgroup_remains_classified_across_restarts`、`migration_feedback_retries_interrupted_read` が各 1 件失敗。復元後はすべて成功。`bash scripts/verify.sh test generation_prunes_only_retired_records_that_are_gone` は修正前 1 件失敗、修正後 1 件成功。
  - `bash scripts/verify.sh test startup_preserves_live_generation_owner` は 1 件成功。再ビルド後に一時ディレクトリへ隔離した `copy.sh` でも、2 台目の起動後に元のスクリプトが生存し、元デーモンの記録を無視した警告が出た。両デーモンを停止して一時ディレクトリを削除した。
  - 元の `bypass.sh` は未実行。旧 cgroup 内から後継デーモンを起動する防御側の統合テストと、権限を変更しない移動拒否の注入で確認した。
  - 最終検証は `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt・Clippy・Rust 957 件成功、失敗 0、ignored 3）、`bash scripts/verify.sh guidance`（ガイド、ログ検査、Python 40 件成功）、`bash scripts/verify.sh tui-deps`、`bash scripts/verify.sh msrv`（Rust 1.94.0 の locked check）、`git diff --check` が成功。`DGC_SUPERVISED=1 cargo test -p dgc-cli --test daemon_cli` は 31 件成功。
  - stable 1.100.1 と `RUSTC_BOOTSTRAP=1 cargo check --locked -Zbuild-std --workspace --all-targets --target <ターゲット>` で `aarch64-apple-darwin` と `x86_64-unknown-freebsd` が成功。FreeBSD は UID 限定経路の未使用分岐で警告 1 件。両 OS の実行テストは未実施。
  - 全体スイート後の `pgrep -af 'dgc daemon run|dgc-fake-provider|sleep 3'` は出力なし（終了 1）。`find /sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup) -maxdepth 2 -name 'dgc-*'` は出力なし（終了 0）。


- 2026-12-13 WP2 独立レビュー対応。別ブートや稼働中の所有デーモンの記録を除外し、起動の停止予算を超えても生存記録を保持して起動する。可変引数の ABI と対象 OS の条件、Git 環境の除去リスト、テスト呼び出しの目印を修正した。
  - 修正前は `bash scripts/verify.sh test <名前>` の `generation_ignores_live_owner_records`、`generation_ignores_previous_boot_records`、`generation_timeout_preserves_live_records`、`generation_compacts_stale_group_records`、`spawned_daemon_runs_from_root_without_repo_env`、`generation_file_is_private_and_never_follows_symlinks`、`resume_refuses_while_previous_provider_survives` が各 1 件失敗した。
  - 修正後は `bash scripts/verify.sh test generation::tests` が 5 件成功。クライアント環境、世代ファイル、プロセスグループ停止、再開拒否の各フィルターは各 1 件成功。`DGC_SUPERVISED=1 cargo test -p dgc-cli --test daemon_cli` は修正前 18 件成功・10 件失敗、修正後 28 件成功。

- 2026-12-13 WP2 Task 4 実地確認（Linux 7.3.8、実プロバイダなし）。
  - `cargo build --locked -p dgc-cli` でデバッグ版を作成した。一時 Git リポジトリに `dgc.json` を書き、0.5 秒ごとに一覧 RPC を呼ぶスクリプトを起動した。cwd は `/tmp/claude-1000/s/591299224842/scratchpad/wp2-field/repo`。同じ親の `root` を `DGC_STATE_ROOT`、`home` を HOME、Git だけを置いた `bin` を PATH に指定した。
  - `/usr/bin/git init -q -b main`、ビルド済み `dgc daemon run`、`dgc --json daemon status`、`dgc --json project add /tmp/claude-1000/s/591299224842/scratchpad/wp2-field/repo`、`dgc --json workspace create --project prj_01a26fc59a437452baa4ccf8a2774b4f`、`dgc script trust --yes --workspace ws_01a26fc59a4875cfa4c8f15d75c86cc6`、`dgc script start loop --workspace ws_01a26fc59a4875cfa4c8f15d75c86cc6`。最初の収容方式は `cgroup`。ループの `dgc script ls --workspace "$DGC_WORKSPACE_ID"`（0.5 秒間隔）は `FORBIDDEN` を 2 回記録。
  - `kill -KILL 1009700` 後もループは生存した。自動起動拒否を 5 回記録し、ロックの PID は変わらず、ソケットに接続できなかった。端末からの `dgc ls` は 0.058 秒で成功。その時点でループとプロセスグループは消滅し、旧 cgroup も削除済み。続く `dgc --json daemon status` は PID 1010144、方式 `cgroup`。ループの成功は 0 回。
  - `dgc daemon stop` 後、両デーモンとループの生存プロセス、旧新の cgroup は 0 件。実地ディレクトリは削除済み。
  - 最終検証は `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt・Clippy・Rust 942 件成功、失敗 0、ignored 3）、`bash scripts/verify.sh guidance`（ガイド、ログ検査、Python 40 件成功）、`bash scripts/verify.sh tui-deps`、`bash scripts/verify.sh msrv`（Rust 1.94.0 の locked check）、`git diff --check` が成功。実プロバイダと macOS は未実行。
  - スイート後の `pgrep -af 'dgc daemon run|dgc-fake-provider|sleep 3'` は出力なし（終了 1）。`find /sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup) -maxdepth 2 -name 'dgc-*'` は出力なし（終了 0）。

- 2026-12-13 WP2 Task 3（Linux、Rust 1.99.0、cgroup v2 委譲あり）。
  - `bash scripts/verify.sh test cgroup_contains_setsid_escapes` は修正前に cgroup 未対応で 1 件失敗、修正後は `setsid` の子も再起動時に停止して 1 件成功。
  - `bash scripts/verify.sh test cgroup_peer_is_supervised` は修正前に cgroup 未対応で CLI 1 件失敗。`bash scripts/verify.sh test cgroup::tests::cgroup_peer_is_supervised` は修正前に同一パスの照合で 1 件失敗。分類の変更だけ無効化すると `bash scripts/verify.sh test cgroups::cgroup_peer_is_supervised` で旧 cgroup の接続が成功して 1 件失敗。復元後は `bash scripts/verify.sh test cgroup_peer_is_supervised` が 2 件成功。
  - `bash scripts/verify.sh test cgroup_path_validation_rejects_foreign_paths` は修正前に拒否の警告がなく CLI 1 件失敗。`bash scripts/verify.sh test cgroup::tests::cgroup_path_validation_rejects_foreign_paths` は修正前に範囲外のパスが受理されて 1 件失敗。修正後は CLI と単体の計 2 件成功。
  - `bash scripts/verify.sh test cgroup_is_removed_on_clean_shutdown` は修正前に cgroup 未対応で 1 件失敗、修正後は cgroup を削除して 1 件成功。
  - `bash scripts/verify.sh test falls_back_to_process_groups_when_cgroup_unavailable` は書き込み拒否の注入で修正前に理由が `unsupported` になり 1 件失敗、修正後は `permission_denied` と警告 1 回を確認して 1 件成功。
  - 全体テストの spawn 検査が収容状態の `.status()` と cgroup モジュールのコマンド型を検出した。名前を変え、`pre_exec` の設定を `spawn_registry` に移した。`bash scripts/verify.sh test socket_auth_daemon_uses_managed_spawn_only` は 1 件成功、上記の Task 3 の 5 フィルターは再実行で計 7 件成功。
  - `cargo test --locked -p dgc-cli --test daemon_cli survivor::cgroups -- --nocapture` は 4 件成功（環境による早期終了なし）。`cargo fmt --all`、`bash scripts/verify.sh guidance`（ガイド、ログ検査、Python 40 件）、`git diff --check` は成功。

- 2026-12-13 WP2 Task 2（Linux、Rust 1.99.0、偽 CLI のみ）。
  - `bash scripts/verify.sh test startup_stops_previous_generation_process_groups` は修正前に SIGKILL 後のスクリプトが再起動後も生存して 1 件失敗、修正後はスクリプトとターン中の偽プロバイダが停止して 1 件成功。
  - `bash scripts/verify.sh test startup_ignores_reused_pids` は修正前に旧記録が置き換わらず 1 件失敗、修正後は開始時刻が異なる `sleep` が生存して 1 件成功。
  - `bash scripts/verify.sh test clean_shutdown_leaves_nothing_to_stop` は修正前に世代ファイルがなく 1 件失敗、修正後は clean で終わる記録の PID が生存して 1 件成功。
  - `bash scripts/verify.sh test resume_refuses_while_previous_provider_survives` は修正前に生存中に再開して 1 件失敗、修正後は `INVALID_STATE` と PID を返し、終了後に再開して 1 件成功。
  - `bash scripts/verify.sh test generation_file_is_private_and_never_follows_symlinks` は修正前にリンクがあっても bind して 1 件失敗、修正後は bind 前に拒否し通常時は 0600 で 1 件成功。
  - `bash scripts/verify.sh test daemon_status_reports_containment` は修正前に方式がなく 1 件失敗、修正後は JSON と人間向け表示を確認して 1 件成功。
  - `cargo fmt --all` と `cargo clippy --locked --workspace --all-targets --all-features -- -D warnings` は成功。
  - 起動時点ですでに回収されたリーダーは、PGID が使用中でも元のグループの同一性を証明できない。件数を警告し、その PGID にシグナルは送らない。現行の `agent.send` は停止中に起動せず `INVALID_STATE` を返すため変更しない。

- 2026-12-13 WP2 Task 1（Linux、Rust 1.99.0、偽 CLI のみ）。
  - `bash scripts/verify.sh test supervised_environment_does_not_autostart` は修正前に `ls` が成功して 1 件失敗、修正後は 1 件成功。
  - `bash scripts/verify.sh test daemon_start_refuses_supervised_environment` は修正前にソケットを bind して 1 件失敗、修正後は 1 件成功（`start`、`run`、`run --detach`）。
  - `bash scripts/verify.sh test spawned_daemon_runs_from_root_without_repo_env` は修正前に cwd が呼び出し元で 1 件失敗、修正後は 1 件成功（相対指定の状態ルートでも確認）。
  - `bash scripts/verify.sh test supervised_children_receive_marker` は修正前にプロバイダの目印が空で 1 件失敗、修正後は 1 件成功（偽プロバイダ、スクリプト、バージョンプローブ）。
  - `cargo fmt --all` と `bash scripts/verify.sh guidance`（ガイド、ログ検査、Python 40 件）成功。

- 2026-12-13 PR #200 の macOS CI。`b26000d` 以降、`purge_bounds_large_dry_run_and_real_batches` は通ったが、`accepts_connections_while_backfilling_archive_times` が補完完了の 10 秒待ちで失敗した（run 49116839353）。3,000 件の書き直しは、各書き込みでファイルとディレクトリを `F_FULLFSYNC` するため遅い。大量の記録を書くテストだけ `BULK_WAIT`（120 秒）にした。Linux では両テストとも成功。

- 2026-12-13 WP5 macOS CI のタイムアウト対応（Linux、Rust 1.99.0、実 CLI のない `PATH`）。
  - `bash scripts/verify.sh test <名前>` で、組ごとの同期、退避中の履歴と重複 purge、最初の同期失敗、unlink 失敗時の復元を個別に検証。修正前と保護を外した場合に各 1 件失敗し、修正後は各 1 件成功。複数の退避を扱う起動時回復と、28,000 件の応答上限も各 1 件成功。
  - `cargo test --locked -p dgc-daemon --lib --test server <名前>` を `purge`（21 件/回）、`retention`（3 件/回）、`backfill`（4 件/回）で各 10 回実行し、全回成功。`cargo test --locked -p dgc-cli --test agent_cli purge` も 10 回すべて成功（2 件/回）。
  - `cargo build --locked -p dgc-cli` のデバッグビルドを比較。Linux tmpfs で 28,000 件の削除 RPC は 3 回の中央値で 1.677 秒 → 1.567 秒。`strace -c -f -e trace=fsync,fdatasync` で 600 件の同期は 1,200 回 → 6 回。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt・Clippy・925 件成功、3 件 ignored）、`bash scripts/verify.sh guidance`（ガイド・ログ検査・Python 40 件）、`bash scripts/verify.sh tui-deps`、`bash scripts/verify.sh msrv`（Rust 1.94.0）、`git diff --check` は成功。macOS は PR の CI で再確認する。

- 2026-12-13 WP5 PR 前の確認（Linux、Rust 1.99.0、実 CLI のない `PATH`）。
  - `bash scripts/verify.sh test purge_cli_reports_ids_dry_run_and_age_cutoff` は dry-run の表示変更前に 1 件失敗、変更後に成功。
  - デバッグビルドの `dgc` で、合成した 600 件（うち 2 日前にアーカイブ 24 件）の一時 `DGC_STATE_ROOT` を使用。`dgc purge --archived-before 1d --dry-run` は 24 件をプレビューして記録を残し、実行で 24 件を削除。`dgc ls` は 576 件、TUI のステータス行も `576 agents`（既定のページ 500 件を超えて取得）。デーモンは停止を確認。
  - `bash scripts/verify.sh rust`（fmt・Clippy・921 件）、`bash scripts/verify.sh guidance`（Python 40 件）。

- 2026-12-13 WP5 再レビュー検証（Linux、Rust 1.99.0、実 CLI のない `PATH`）。
  - `bash scripts/verify.sh test <名前>` で、明示中断・中断付き送信・provider 停止失敗のアーカイブ抑止、退避の起動時復元 2 ケース、heartbeat の登録拒否を個別に検証。保護を外すと各 1 件失敗、復元後は各 1 件成功。Codex の中断結果、Claude の非成功結果、schedule show の表示は修正前に各 1 件失敗し、修正後に各 1 件成功。
  - `cargo test --locked -p dgc-daemon --lib --test server <名前>` を `purge`（17 件/回）、`retention`（3 件/回）、`backfill`（4 件/回）で各 30 回実行し、全回成功。`cargo test --locked -p dgc-cli --test agent_cli purge` も 30 回すべて成功（2 件/回）。`strace` で退避 rename、ディレクトリ同期、記録 unlink、ディレクトリ同期、退避の削除の順序を確認。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt・Clippy・921 件成功、3 件 ignored）、`bash scripts/verify.sh guidance`（ガイド・ログ検査・Python 40 件）、`bash scripts/verify.sh tui-deps`、`bash scripts/verify.sh msrv`（Rust 1.94.0）、`git diff --check` は成功。実プロバイダーと macOS は未実施。

- 2026-12-12 WP5 レビュー最終検証（Linux、実 CLI のない `PATH`）。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt・Clippy・913 件）、`bash scripts/verify.sh guidance`（ログ検査・Python 40 件）、`bash scripts/verify.sh tui-deps`、`bash scripts/verify.sh msrv`（Rust 1.94.0）、`git diff --check` は成功。
  - `bash scripts/verify.sh test <名前>` で `agent_list_exact_budget_includes_next_cursor`、`subscription_ended_closes_only_the_matching_stream`、`list_agents_rejects_equal_and_descending_cursors`、`retention_skips_entire_pass_when_clock_is_behind` は各 1 件成功。カーソルの計上、購読の終了、降順の拒否、時計の比較を個別に外すと各 1 件失敗した。接続中の補完、purge 後のログ終了コード、archive・resume の旧タイトルにも回帰テストを追加した。
  - `cargo build --locked -p dgc-cli` のデバッグビルドで、28,000 件の purge 中の別エージェントへの send は 1,798.2 ms → 5.2 ms。dry-run と実削除の応答は 786,361 B。40,000 件の ls は 47.673 s → 3.945 s。実プロバイダーと macOS は未実施。

- 2026-12-12 WP5 レビュー対応（スケジュール）。`bash scripts/verify.sh test schedule_archive_when_done_only_after_successful_turn` と `bash scripts/verify.sh test schedule_cli_accepts_archive_when_done_flag` は変更前に各 1 件失敗（正常終了時も停止、未登録のフラグ）、変更後は各 1 件成功。失敗通知でアーカイブを抑止する判定を外すと、失敗ターンが `archived` になり 1 件失敗。

- 2026-12-12 WP5 レビュー対応（purge）。`bash scripts/verify.sh test <名前>` を `purge_retries_snapshot`、`purge_detaches_state`、`purge_bounds_large`、`startup_finishes_interrupted_purge`、`purge_reports_a_target_failure`、`purge_stops_when_ancestry`、`purge_cli_reports_ids` に実行し各 1 件成功。作成世代の照合・記録 unlink を個別に外すと対応テストが各 1 件失敗。大量応答・起動時の退避復旧・個別削除の続行・CLI 件数は実装前に各 1 件失敗。

- 2026-12-12 WP5 Task 4（Linux、Rust 1.99.0、実 CLI を含まない `PATH`）。
  - `bash scripts/verify.sh test retention_days_is_validated` と `bash scripts/verify.sh test retention_purges_old_archived_agents_at_startup` は実装前に各 1 件失敗（未定義の設定）。設定の追加後も起動時テストは古い記録が残り 1 件失敗。起動時と毎時の purge を接続した後は各 1 件成功。
  - 独立レビュー後に `bash scripts/verify.sh test create_excludes_archive_until_initial_actor_registration` と `bash scripts/verify.sh test purge_stops_when_ancestry_records_cannot_be_read` を実行。修正前は各 1 件失敗（actor 登録前の排他なし、読み取り失敗時も親を削除）。修正後は各 1 件成功。`bash scripts/verify.sh test purge_archived_before_uses_archived_at`（起動時刻と一致）と `bash scripts/verify.sh test agent_roundtrip_with_optional_fields_absent`（旧形式の既定値）は各 1 件成功。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（整形・Clippy・898 件）、`bash scripts/verify.sh guidance`（ログ検査・Python 40 件）、`bash scripts/verify.sh tui-deps`、`git diff --check` は成功。
  - `cargo build --locked -p dgc-cli` 後、一時 `DGC_STATE_ROOT` の合成記録で CLI 10,501 件、MCP のアーカイブ済み子孫 10,000 件、TUI の未アーカイブ 501 件を確認。TUI は `tmux capture-pane -p` で記録。実プロバイダと macOS は未実行。

- 2026-12-12 WP5 Task 3（Linux、Rust 1.99.0、実 CLI を含まない `PATH`）。
  - `bash scripts/verify.sh test <名前>` を `purge_removes_only_archived_agents`、`purge_keeps_archived_parents_of_live_children`、`purge_does_not_follow_symlinks`、`purge_dry_run_changes_nothing`、`purge_archived_before_uses_archived_at`、`purge_races_with_resume_and_send`、`purge_ends_the_target_subscription`、`supervised_connections_cannot_purge`、`purge_cli_reports_ids_dry_run_and_age_cutoff` に個別に実行。修正前は各 1 件失敗（RPC またはサブコマンド未登録）、修正後は各 1 件成功。
  - `cargo fmt --all`、`bash scripts/verify.sh test socket_auth_classifies_every_rpc_method_for_each_context`（1 件）、`bash scripts/verify.sh guidance`（ログ検査を含む、Python 40 件）、`git diff --check` は成功。

- 2026-12-12 WP5 Task 2（Linux、Rust 1.99.0、実 CLI を含まない `PATH`）。
  - `bash scripts/verify.sh test <名前>` を `agent_list_pages_stay_under_the_budget`、`agent_list_limit_and_after`、`agent_list_filters_descendants_and_workspace`、`ls_all_lists_thousands_of_agents`、`list_agents_returns_only_descendants` に個別に実行。修正前は各 1 件失敗（予算超過、件数や子孫の条件を無視、CLI の 1 MiB 超過、MCP のフィルタ指定なし）。修正後は各 1 件成功。
  - `cargo fmt --all`、`bash scripts/verify.sh test snapshot`（29 件）、`bash scripts/verify.sh test agent_lists_are_objects_and_errors_keep_their_codes`（1 件）、`git diff --check` は成功。

- 2026-12-12 WP5 Task 1（Linux、Rust 1.99.0、実 CLI を含まない `PATH`）。`bash scripts/verify.sh test <名前>` を `long_titles_are_cut_at_a_char_boundary`、`schedule_titles_are_bounded`、`oversized_labels_are_rejected`、`legacy_titles_are_only_cut_in_rpc_responses` に個別に実行。修正前は各 1 件失敗（未切り詰めまたは不正ラベル受理）。`cargo fmt --all` 後は各 1 件成功。

- 2026-12-12 WP1 再レビューの nit 対応（Linux、Rust 1.99.0）。初回の `system/init` より前に `system/status` が来た場合は、それを基準にして同じモードを二重に記録しない（新規 `a_status_before_the_first_init_sets_the_permission_mode_baseline`。判定を戻すと失敗）。人間向けの表示を、変化しない初回記録にも合う `permission mode: MODE` に改め、文字列でないモードは無視すると README に明記した。`bash scripts/verify.sh rust` と `guidance` は成功。
- 2026-12-12 WP1 独立レビューへの対応（Linux、Rust 1.99.0、偽 Claude、実 CLI を除いた `PATH`）。
  - `bash scripts/verify.sh test <名前>` で `claude_warns_about_initial_project_permission_mode`、`claude_records_initial_plan_mode_after_resume`、`claude_flags_auto_approve_mode_change`、`claude_records_mode_from_second_turn_init` は修正前に各 1 件失敗し、修正後に各 1 件成功。第 2 ターンの `init` の処理と中断後のモード通知の保持を個別に外すと、対応するテストが各 1 件失敗した。保持を戻した `claude_interrupt_keeps_late_permission_mode_change` と、新しい再開通知を確認する `claude_resume_passes_session_id` は各 1 件成功。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（整形・Clippy・876 件）、`bash scripts/verify.sh guidance`（文書・ログ検査・Python テスト 40 件）、`bash scripts/verify.sh tui-deps`、`git diff --check` は成功。新規 fixture を一時 `DGC_STATE_ROOT` で再生し、TUI の初回 `acceptEdits` 警告を `tmux capture-pane -p` で記録した。今回の確認は実 CLI と macOS を使用していない。
- 2026-12-12 WP1 の実機確認（Linux 7.3.8、Claude Code 2.1.346、`--model haiku`（`claude-haiku-5-5`）、自動承認なし、一時 `DGC_STATE_ROOT` と使い捨てリポジトリ、デーモンの環境に `CLAUDE*` 変数なし）。このブランチの dgc で次を確認した。
  - `--mode plan` で `python3 -c 'print(6*7)'` を依頼すると、`permission requested (command): Bash: ...` として届いた。deny で `tool error: Denied by dgc user` になり、コマンドは実行されなかった。修正前は同じ依頼が分類器の承認で実行された（fixture `plan_mode_classifier`）。
  - モード指定なしで「EnterPlanMode を呼んでから Bash」を依頼すると、`permission mode changed to plan` が記録され、続く Bash は権限要求として届いた。deny した。
  - 従来の流れ: `touch hello.txt` の allow で実行されファイルが作られた。中断後の追送は `ok` を返した。`daemon stop` 後の `resume` と追送で前のターンの内容（hello.txt）を答えた。`--mcp` 付きの起動も応答した。終了後に残ったプロセスはなかった。
  - これらの結果から、検証済みの Claude バージョンを 2.1.346 に更新した。Codex は 0.173.0 のまま（WP1 は Codex を変更しない）。
- 2026-12-12 WP1 Task 2〜4 のローカル検証（Linux、Rust 1.99.0、偽 Claude）。
  - `bash scripts/verify.sh test <名前>` を `claude_launch_disables_auto_mode_during_plan`、`claude_records_permission_mode_change`、`claude_flags_auto_approve_mode_change`、`permission_mode_change_marks_auto_approve_in_transcript` に実行した。実装前は各 1 件失敗。実装後は順に 1、1、1、2 件成功。Codex が追加した `dgc attach` は範囲外のため、レビュー前に取り除いた。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（整形・Clippy・872 件）、`bash scripts/verify.sh guidance`（文書・ログ検査・Python テスト 40 件）、`bash scripts/verify.sh tui-deps`、`git diff --check` は成功。
  - 一時 `DGC_STATE_ROOT` の合成シナリオで TUI を起動し、`tmux capture-pane -p` で `acceptEdits` の `[auto]` 警告と `default` への復帰を記録した。
  - 初回検証ではデーモンの自動検出が継承 `PATH` 上の実 CLI に `--version` を照会する構成だった。新規 CLI テストの探索先を空にし、実 CLI を含まない `PATH` で全ローカルゲートを再実行した。実セッションと macOS は未検証。
- <a id="監督プロセスからのソケット認可"></a> 2026-12-07 監督プロセスからのソケット認可の導入（Linux、Rust 1.99.0）。
  - 2026-12-02 の記録では、Codex 0.173.0 の `workspace-write` で承認要求なしに `dgc permit ls --json` が応答した。ホスト PID の系譜は Codex のサンドボックスを経由して app-server とデーモンに到達した。`read-only` では `EPERM`、Codex の `untrusted` と Claude の既定モードでは承認要求を観測した。
  - 導入時は `bash scripts/verify.sh test socket_auth` の 12 件と `bash scripts/verify.sh rust` の整形・Clippy・858 件が成功した。`bash scripts/verify.sh guidance` は文書・ログの検査と Python テスト 40 件が成功。ユーザー専用 RPC の判定を一時的に緩めると Linux の統合 2 件が失敗し、元の判定では両方成功した。
- 2026-12-07 ソケット認可のレビュー対応（Linux、Rust 1.99.0）。
  - MCP の 7 ツール、MCP 無効またはアーカイブ済みの呼び出し元の拒否、受理時刻フォールバック、停止時の孤児の終了と回収を確認した。停止時の回収を無効にした一時ビルドでは、同じ PID と開始時刻の孤児が生存して統合テストが失敗した。
  - `bash scripts/verify.sh test socket_auth` は 17 件、`cargo fmt --all` と `bash scripts/verify.sh rust` は整形・Clippy・863 件が成功。`bash scripts/verify.sh guidance` の文書・ログ検査と Python テスト 40 件、`git diff --check` も成功。実プロバイダーと macOS の検証は次の作業に残した。
- 2026-12-07 ソケット認可の実プロバイダ確認（Linux 7.3.8、`d4dec4c` のデバッグビルド、PASS）。Codex CLI 0.174.0（`gpt-6-luna`）と Claude Code 2.1.337（`haiku`、dgc の表示は untested）。使い捨て Git リポジトリと一時 `DGC_STATE_ROOT`、デーモン環境の `CLAUDE*` 0 件。自動承認モードは使っていない。
  - Codex `workspace-write`（承認要求なしで実行）: エージェントが実行した `dgc permit allow <実在しない ID>` は `daemon error -32011: not allowed from a supervised agent's process`、終了コード 1。同じコマンド内の `dgc --json permit ls` は成功した。
  - Codex `workspace-write --mcp`: MCP の `create_agent` と `wait_agent` は Codex が承認を求め、要約を確認してユーザー接続から許可した。子は `parent_id` が親、`workspace-write`、自動承認なしで作成され、`last_answer` は `ok`。
  - Claude `manual --mcp`: `mcp__dgc__create_agent` と `mcp__dgc__wait_agent` を許可し、子は `parent_id` が親、自動承認なしで作成され `ok` と応答した。
  - デーモン停止後に dgc 由来のプロセスは残らず、一時ディレクトリを削除した。macOS の検証は CI に残る。
- 2026-12-07 ソケット認可の再レビュー対応（Linux、Rust 1.99.0）。
  - 追加テスト: 停止に応答しない provider の別セッション子孫が `dgc daemon stop` 後に残らないこと、起動前からの子が停止後も生存すること、前面デーモンの SIGHUP 停止、停止・失敗・アーカイブ済みの呼び出し元からの範囲付き操作の拒否。
  - `bash scripts/verify.sh test socket_auth` は 21 件成功。停止時の actor 中止を一時的に無効にすると、応答しない provider のテストで子孫が生存して失敗し、戻すと成功した。SIGHUP の無視判定を外すと、`nohup` 相当のデーモンが停止してテストが失敗した。

- 2026-12-02 Part 2 実プロバイダ受け入れ（Linux、Rust 1.99.0）。Claude Code 2.1.334 と Codex CLI 0.173.0 の両方を `tested` と表示。送信は Claude 21、Codex 26 件（再試行・中断・親子・不正モデル拒否を含む）。Codex は `model/list` で確認した `gpt-6-luna`、`low`。使い捨て Git リポジトリ 3 件、専用状態と設定、子環境の `CLAUDE*` 0 件。

  | 項目 | 結果と観測 |
  |---|---|
  | A 基本フロー | PASS（両方）。worktree 作成、別呼び出しからの許可と拒否、キューの順次完了、実行中の中断と置換、デーモン再起動と文脈の保持、worktree・ブランチ削除。中断済み本文は置換入力や idle より先に `dgc logs` に出た。未追跡ファイルがある状態での削除は拒否された。 |
  | A Claude 開始前中断 | PASS。旧入力に UUID。中断要求から約 24 ms で空配列の応答、約 31 ms で旧 init、約 33 ms で旧結果。次のターン自身だけが完了し、旧結果の誤帰属はなかった。 |
  | B 不正モデル | PASS（両方）。Claude は HTTP 404 と `is_error:true`、Codex は `modelNotFound` と `status:"failed"` を確認。CLI の履歴にエラーが残り、最終状態 idle、後続操作も成功。 |
  | C プロファイル・引き継ぎ | PASS。両プロファイルを使用。プレビューでプロバイダ起動なし。Claude から Codex への引き継ぎで 1 ターン完了。 |
  | D スケジュール・ハートビート | PASS（両方）。一覧・表示・一時停止・再開・即時実行・削除。スケジュールのエージェントは完了後に停止し、ハートビートは 1 回送信して削除した。 |
  | E スクリプト | PASS（修正後）。一覧・信頼・起動・ログ・停止、変更後は `script_file_changed`、再信頼後に起動・停止。 |
  | F MCP 親子 | PASS（両方）。作成と待機を個別に許可し、親と同じモードの子 1 件が完了。アーカイブ後に対象の MCP プロセスは 0 件。 |
  | G TUI | PASS（両方）。開いた直後、未読時、間を飛ばす `End` の後は許可されず、先頭から順に読んだ後の許可でファイル作成。伏せ字済み tmux 画面 6 件を保存。 |
  | H 安全性 | PASS。ソケット 0600、ディレクトリ 34 件が 0700、状態ファイル 58 件が 0600。対象デーモンの TCP/UDP 待受 0 件、Unix ソケット 1 件、機密ログ検査の該当 0 件。停止後の対象プロセス 0 件。 |

  `cargo build --locked -p dgc-cli --bin dgc` が成功。修正後の `bash scripts/verify.sh rust` は Rust 846 件、`bash scripts/verify.sh guidance` は Python 40 件を含め成功。macOS 実機は未実施。

- 2026-12-02 Part 2 のスクリプト起動エラー修正（Linux、Rust 1.99.0）
  - 使い捨てワークスペースの既存の信頼と異なる設定で、修正前は `script_untrusted` を返していた。新規の CLI テストは理由コードのアサーションで失敗した。修正後は `script_file_changed` と再確認の案内を表示し、再信頼後に起動・停止できた。未信頼の起動は従来どおり拒否する。
  - `bash scripts/verify.sh test script_start_rejects_changed_file_with_review_hint` と `bash scripts/verify.sh test untrusted_and_changed_files_cannot_start` が成功。`cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 846 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ検査、Python 40 件）が成功。

- 2026-12-02 wire 再記録のレビュー対応（Linux、Rust 1.99.0）
  - `bash scripts/verify.sh test claude_interrupt_queued_prompt_after_grace_preserves_replacement` は修正前に失敗。旧 `aborted_streaming` が次ターンのエラーと完了になり、次ターン自身の本文が欠けた。UUID が receipt に入る修正後は次ターンの本文と完了を確認した。receipt 省略時の旧入力の追跡と、initialize 応答前に失敗する再開の `Spawn` エラーも確認した。
  - `cargo build --locked -p dgc-daemon --bin dgc-fake-provider` 成功。`bash scripts/verify.sh test` は `claude_interrupt`（20 件）、`claude_`（43 件）、`codex_`（41 件）、`interrupt`（43 件）が成功。新規 3 件を各 20 回、延べ 60 件実行してすべて成功。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 845 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ検査、Python 40 件）、`bash scripts/verify.sh msrv`（Rust 1.94.0）、`bash scripts/verify.sh tui-deps` が成功。実プロバイダのモデル呼び出しは 0 件。

- 2026-12-02 実プロバイダの wire 再記録（Linux、Rust 1.99.0）
  - Claude Code 2.1.334（`--model haiku`、入力 16 件）、Codex CLI 0.173.0（`model/list` で確認した `gpt-6-luna`、`effort: low`、モデル呼び出し用の入力 13 件）を使い捨て Git リポジトリで記録した。両 CLI で一時ディレクトリ内の `touch hello.txt` を 1 回ずつ個別に許可し、拒否試行ではファイルが作成されなかった。
  - 比較可能なシナリオに破壊的な wire 差分はなかった。Claude の追加フィールドと両 CLI の中断・再開・承認の結果を[フィクスチャの Wire notes](../../crates/dgc-daemon/tests/fixtures/README.md)に記載した。不正モデルの旧記録に基づく再生用テストを残し、実機のエラー記録では Claude の存在しないセッションと Codex の無効な RPC を使った。実機での再記録は stdio まで。
  - `cargo build --locked -p dgc-daemon --bin dgc-fake-provider` 成功。`cargo test --locked -p dgc-daemon --test claude_adapter --test codex_adapter --test agent_manager --test server` は 184 件成功。`cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 842 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）が成功。macOS 実機は未実行。

- 2026-12-02 M1 Task 14 の再レビュー対応（Linux、Rust 1.99.0）
  - `b289e41` では `bash scripts/verify.sh test claude_interrupt_content_order_when_empty_receipt_precedes_old_init` が失敗した。空の receipt で早く戻り、遅れて届く旧 `init` と出力が中断のスナップショットに入らなかった。修正後は旧出力を次の入力前に受け取り、旧 `result` を消費し、次のターンが自身の `result` で完了した。
  - `cargo build --locked -p dgc-daemon --bin dgc-fake-provider` が成功。 `bash scripts/verify.sh test claude_interrupt_content_order_when_`（3 件）、`bash scripts/verify.sh test claude_interrupt`（18 件）、`bash scripts/verify.sh test codex_interrupt`（9 件）、`bash scripts/verify.sh test interrupt`（41 件）が成功。未開始入力の合成テスト 3 件を `cargo test --quiet --locked -p dgc-daemon --test claude_adapter claude_interrupt_content_order_when_` で 20 回実行し、延べ 60 件が成功した。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 842 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）が成功。macOS と実プロバイダーは未検証。

- 2026-12-02 M1 Task 14 のレビュー対応（Linux、Rust 1.99.0）
  - 修正前の `bash scripts/verify.sh test interrupt_review` は Claude の 2 件が失敗した。応答後の上限超過で次の入力を `Failed` として拒否し、連続中断では今回の出力が履歴から欠けた。`bash scripts/verify.sh test codex_interrupt_review_idle_skip` は次のターンを `Running` に保てず失敗し、`bash scripts/verify.sh test claude_interrupt_content_order_when_first_turn_never_started` は 500 ミリ秒の制限を超えて失敗した。
  - `cargo build --locked -p dgc-daemon --bin dgc-fake-provider`、`bash scripts/verify.sh test claude_interrupt`（17 件）、`bash scripts/verify.sh test codex_interrupt`（9 件）、`bash scripts/verify.sh test interrupt`（40 件）が成功。新規 3 件と待機時間を検査するよう変更した 1 件を各 20 回実行し、延べ 80 件が成功。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 841 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）が成功。macOS と実プロバイダーは未検証。

- 2026-12-02 M1 Task 14 の Claude 中断時の履歴順序（Linux、Rust 1.99.0）
  - `cargo build --locked -p dgc-daemon --bin dgc-fake-provider` が成功。修正前の `bash scripts/verify.sh test claude_interrupt_content_order` は 4 件すべて履歴順序のアサーションで失敗した。応答後のテキスト・ツール・エラーが `Idle` の後に残り、満杯のチャネルの後続出力も `Idle` をまたいだ。割り込み送信では旧テキストが次の `TurnStarted` より後に記録され、`result` 欠落時は期限後の旧テキストも次のターンに混じった。
  - 修正後の `bash scripts/verify.sh test claude_interrupt`（15 件）、`bash scripts/verify.sh test codex_interrupt`（8 件）が成功。新規の順序・期限切れの 6 件を `cargo test --quiet --locked -p dgc-daemon --test claude_adapter claude_interrupt_content_order` で 20 回繰り返し、延べ 120 件が成功した。通常中断、割り込み送信、steer のフォールバック、満杯のチャネルと待ち行列、結果欠落、未開始の入力が消える場合と残る場合を検証した。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 838 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）が成功。既存の idle-skip、バッファ上限・終了通知、権限取り消し、中断失敗、キュー破棄と、新規の中断時の遅延終了処理のテストが通った。macOS と実プロバイダーは未検証。

- 2026-12-02 優先度 3 のレビュー対応（Linux、Rust 1.99.0）
  - `bash scripts/verify.sh test script_trust_fails_if_stdout_closes_before_trust_rpc` は修正前に終了コード 0 を検出して失敗した。修正後の `bash scripts/verify.sh test script_trust` は 7 件成功。stderr に診断を出せる場合と stderr も閉じた場合の両方で、終了コード 1 と後続の `script_untrusted` を確認した。
  - `bash scripts/verify.sh test stdout_pipe_is_closed`（`logs` と `handoff --dry-run`、2 件）、`bash scripts/verify.sh test provider::resolve::tests`（4 件）、`bash scripts/verify.sh test state_root`（4 件）が成功。Python で `dgc tui --json` の stderr の読み端を閉じると、通常の終了コード 1 が 101 になる既存の挙動を再現した。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 831 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）が成功。macOS と実プロバイダーは未検証。

- 2026-12-02 優先度 3 の診断・開発時の検査（Linux、Rust 1.99.0）
  - 修正前に `bash scripts/verify.sh test <名前>` で `long_state_root_is_rejected_before_startup` の `SUN_LEN`、`mcp_reports_the_long_state_root_limit` の `daemon_io`、`logs_exits_quietly_when_stdout_pipe_is_closed` の panic を再現した。修正後は `state_root`（4 件、100/101 バイト境界を含む）、`logs_exits_quietly_when_stdout_pipe_is_closed`、`dgc_reports_its_name_and_version`、`provider::resolve::tests`（4 件）が成功。
  - 合成のバージョン `9.8.7` を使う `rustc --edition=2024 --test crates/dgc-cli/tests/version.rs` では、直書きの期待値で失敗し、`CARGO_PKG_VERSION` を参照すると成功した。Python の変異検証では旧テストは Clippy を取り除いても成功した。修正後は `rust` から Clippy を外すケースと `test` に Clippy を足すケースの両方を検出した。
  - `strace` でデーモンの単体テストを並列実行し、`execve` を 10 ms 遅延させた修正前の 36 回中 1 回で `configured_path_wins_and_version_decides_tested` が `Some("0.171.0")` に対して `None` を返した。同じ実行で `ETXTBSY` を観測し、fork した子だけが書き込み FD を保持する合成ケースでも errno 26 を確認した。遅延なしの 12 回は修正前後とも成功。修正後の遅延つき 36 回で失敗と `ETXTBSY` はともに 0 件。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 829 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）が成功。macOS と実プロバイダーは未検証。

- 2026-12-02 優先度 2 の並行操作への再レビュー対応（Linux、Rust 1.99.0）
  - `bash scripts/verify.sh test prepared_handoff_waits_for_workspace_archive` は handoff の共有ロック取得を外すと、ログと Git の準備後にアーカイブ確定前の応答を検出して失敗した。ロックの復元後はアーカイブ中に待機し、確定後に `workspace_archived` を返して起動レコードを増やさないことを確認した。新規テストは分離実行で 20 回成功。
  - `cargo test --locked -p dgc-daemon --test agent_manager`（67 件）、`cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 825 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）が成功。macOS と実プロバイダーは未検証。

- 2026-12-02 優先度 2 の並行操作へのレビュー対応（Linux、Rust 1.99.0）
  - 別ワークスペースの create/resume と同じワークスペースの dry-run を、アーカイブを保留して検証した。旧実装では失敗し、修正後は保留中に完了した。同一ワークスペースの起動拒否と、利用者がいなくなったロック登録の解放も確認した。tick の起動中に remove、remove のエントリ保持中に tick を実行する 2 ケースは修正前後とも成功。MCP は 2 回目の ping とデーモンへの往復でも追加要求による接続が増えないことを確認した。
  - `cargo build --locked -p dgc-daemon --bin dgc-fake-provider`、`cargo test --locked -p dgc-daemon --test agent_manager --test schedule --test server`（128 件）、`cargo test --locked -p dgc-cli --test mcp`（21 件）、`cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 824 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）が成功。対象 8 件の分離実行は各 20 回成功。macOS と実プロバイダーは未検証。

- 2026-12-02 優先度 2 の並行操作（Linux、Rust 1.99.0）
  - `bash scripts/verify.sh test <名前>` で修正前に archived ワークスペースに残る稼働エージェント、保存失敗後の古い runs、24 件の MCP 待機による 48 接続を再現した。tick/run/remove の競合テストは修正前から成功し、remove 後に起動・再保存せず、先行の実行を一度だけ記録した。修正後は 4 件とも成功し、分離実行で各 20 回成功した。
  - `cargo build --locked -p dgc-daemon --bin dgc-fake-provider`、`cargo test --locked -p dgc-daemon --test agent_manager --test schedule --test server`（125 件）、`cargo test --locked -p dgc-cli --test mcp`（21 件）、`cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 819 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）が成功。macOS と実プロバイダーは未検証。

- 2026-12-02 actor 終了時の後始末へのレビュー対応（Linux、Rust 1.99.0）
  - `bash scripts/verify.sh test <名前>` で発生箇所の欠落、`Starting` の走査、復旧警告のエラー欠落をそれぞれ再現し、修正後に成功した。破損行を含むログで取消済みの要求に追記されず、未解決の要求だけに取消が 1 件付くことも確認した。追加・更新した 5 件のテストは分離実行で各 20 回成功。
  - `cargo build --locked -p dgc-daemon --bin dgc-fake-provider`、`cargo test --locked -p dgc-daemon --test agent_manager --test server`（96 件）、`cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 815 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）が成功。macOS と実プロバイダーは未検証。

- 2026-12-02 actor 終了時の後始末（Linux、Rust 1.99.0）
  - 個別の `bash scripts/verify.sh test <名前>` で panic 後に残る live 登録・保留 2 件と、再起動時に欠ける取消 2 件を再現した。修正後は保留の取消が各 1 回、fake provider のプロセスグループ消滅、再開とアーカイブを確認した。Idle 中の終了と権限待ち中のアーカイブは修正前から成功。旧 actor と新しい live 登録の競合はチャネル照合を外すと失敗した。
  - `cargo build --locked -p dgc-daemon --bin dgc-fake-provider`、`cargo test --locked -p dgc-daemon --test agent_manager --test server --test claude_adapter --test codex_adapter`（168 件）、`cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 812 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）が成功。
  - actor panic、再起動時の取消と走査上限、Idle 中の終了、権限待ち中のアーカイブ、panic の標準エラー出力の各テストを分離実行し、各 20 回成功した。
  - 全体検証の初回は既報の `configured_path_wins_and_version_decides_tested` がバージョンを取得できず失敗。対象の単独実行と全体の再実行は成功した。macOS と実プロバイダーは未検証。

- 2026-12-02 PR #192 の CI 修正へのレビュー対応（Linux、Rust 1.99.0）
  - 終了処理を外すと上限超過後の `kill(pid, 0)` が `0` になりテストが失敗。終了処理を復元すると、`Exited` とチャネル閉鎖の後に `ESRCH` を確認できた。上限を `>=` で比較した負例ではちょうど 2,048 件のケースが失敗し、`>` で成功。最初の権限拒否を満杯の stdout に連動させたテストは、待ち手の登録を前に移すと成功した。
  - fake-provider のビルド、`cargo test --locked -p dgc-daemon --test claude_adapter --test agent_manager --test server`（121 件）、`cargo test --locked -p dgc-cli --test tui_backend`（162 件）、`cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 805 件）が成功。大量出力、上限超過、上限ちょうど、満杯時の中断、満杯時の権限拒否は各 20 回成功。
  - `bash scripts/verify.sh guidance` が成功。macOS 上での実行、macOS の型検査（対象ターゲット未導入）、実プロバイダ確認は未実施。

- 2026-12-02 PR #192 の CI 失敗対応（Linux、Rust 1.99.0）
  - Linux CI では通常の大量出力で `backend_history_pages_until_done` がエージェントの異常終了を検出した。macOS CI では従来の上限テストの `killpg(pgid, 0)` が `EPERM` を返した。上限テストは制御応答待ちに上限を超えさせ、子プロセスの終了処理後に発行される固定診断付きの `Exited` とチャネル閉鎖を確認する。
  - `bash scripts/verify.sh test claude_output_flood_applies_backpressure_without_failing` は `0bec9d7` で固定の上限超過診断付きの `Exited` を受けて失敗した。修正後は大量出力・制御待ち上限・満杯時の中断が成功し、大量出力と制御待ち上限はそれぞれ分離実行で 20 回成功。
  - fake-provider のビルド、`cargo test --locked -p dgc-daemon --test claude_adapter --test agent_manager --test server`（119 件）、`cargo test --locked -p dgc-cli --test tui_backend`（元の履歴テストを含む 162 件）、`cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 803 件）、`bash scripts/verify.sh guidance` が成功。macOS 実行と実プロバイダ確認は未実施。固定ツールチェーンに `aarch64-apple-darwin` がなく、同ターゲットの型検査も未実施。

- 2026-12-02 Claude 中断順序のレビュー対応（Linux、Rust 1.99.0）
  - `bash scripts/verify.sh test claude_event_backlog_overflow_drains_then_exits_once` は、上限の比較を `>=` から `>` に変えた負例では fake のプロセスグループが終了せず失敗し、復元後は成功。固定診断付きの `Exited` 1 件、出力順、チャネル閉鎖を確認した。分離実行でも 20 回連続で成功した。
  - `cargo check --locked -p dgc-daemon` は中断期限を manager の上限と同値にした負例でコンパイルエラーになり、20 秒に戻すと成功。fake-provider のビルド、`cargo fmt --all`、`cargo test --locked -p dgc-daemon --test claude_adapter --test agent_manager --test server`（118 件）が成功。
  - `bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 802 件）と `bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）が成功。実プロバイダと macOS は未実行。

- 2026-12-02 M1 Task 11 の Claude 中断順序修正（Linux、Rust 1.99.0）
  - `bash scripts/verify.sh test claude_interrupt` は修正前に既存 4 件成功・新規 4 件失敗、修正後に 8 件成功。(b) の共通 actor 経路は #191 の `codex_interrupt_error_with_pending_approval_resolves_it`（1 件成功）、Claude 側は `claude_interrupt_drops_buffered_cancelled_permission` で確認した。
  - `cargo build --locked -p dgc-daemon --bin dgc-fake-provider`、`cargo test --locked -p dgc-daemon --test claude_adapter --test agent_manager --test server`（117 件）、`cargo fmt --all` が成功。
  - `bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 801 件）と `bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）が成功。実プロバイダと macOS は未実行。実機の `result1` と `init2` の順序確認は保留。

- 2026-12-02 Codex 中断失敗のレビュー対応（Linux、Rust 1.99.0）
  - `bash scripts/verify.sh test codex_interrupt` は修正前に 7 件成功、バッファ内の取消済み承認のテストが失敗。修正後は 8 件成功。完了通知が `{}` と `-32600` に先行する順序も検証した。
  - `cargo test --locked -p dgc-daemon --test codex_adapter --test agent_manager --test server` は計 131 件成功。`cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 797 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）が成功。作業フォルダに `fix1-*.log` を保存した。実プロバイダと macOS は未実行。

- 2026-12-02 M1 Task 12 の Codex 中断失敗修正（Linux、Rust 1.99.0）
  - `bash scripts/verify.sh test codex_interrupt_error` は修正前に 3 件失敗、修正後に 3 件成功。完了通知とエラーの両順序、承認の取消、次の送信とキューの再開を確認した。
  - `cargo build --locked -p dgc-daemon --bin dgc-fake-provider` と `cargo test --locked -p dgc-daemon --test codex_adapter --test agent_manager --test server` が成功。対象は計 129 件。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 795 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）が成功。ログは作業フォルダに保存した。実プロバイダと macOS は未実行。

- 2026-11-27 M6 最終レビュー修正（Linux、Rust 1.99.0）
  - RED/GREEN で子の起動モードと保存値、ターン外 elicitation の固定エラー、モデル検証、MCP パニック後のリクエスト ID 付き応答を確認した。対象の `agent_manager` 56 件、`claude_adapter` 24 件、`codex_adapter` 37 件、MCP の結合 20 件・単体 2 件が PASS。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 790 件）、`guidance`（機密ログ検査、Python 40 件）、`tui-deps`、`msrv`（Rust 1.94.0）が PASS。作業フォルダに `final-fix-*.log` を保存。
  - この修正では偽プロバイダを使用した。実プロバイダ CLI と macOS の再検証は未実施。

- 2026-11-27 M6 Task 5 レビュー対応（Linux、Rust 1.99.0）
  - RED は起動引数の不足と必須 MCP が欠けた状態での `Idle` 到達を検出した。GREEN は `cargo test --locked -p dgc-daemon --test codex_adapter --test agent_manager` で 90 件 PASS。`full-access` と通常モード、MCP 無効時の引数、必須サーバー失敗時の `Failed` と Error、フォームの拒否、および次ターン中に届いた旧ターン要求の取り消しを確認した。セッション許可の単体テストも PASS。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 785 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）が PASS。作業フォルダに `task-5-fix1-*.log` を保存。
  - Codex CLI 0.172.0 と `gpt-6-luna` の親子で実機検証。Task 4 と同じ隔離手順で、既定の `workspace-write` による `dgc run --mcp` を本番の起動引数で実行した。親の `create_agent` と `wait_agent` の 2 件を `dgc permit allow` で個別に許可した。子 1 件が完了し、`wait_agent` は `last_answer="OK"`、`timed_out=false` を返した。親の最終回答も `OK`。デーモン停止と一時ディレクトリの削除を確認した。

- 2026-11-27 M6 Task 5（Linux、Rust 1.99.0）
  - `bash scripts/verify.sh test elicitation` は実装前に 5 件失敗、実装後に 5 件 PASS。許可と拒否、中断と停止、フォーム拒否、要約と元データの上限を確認した。既存の CLI と TUI のエスケープテストも PASS。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 783 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）、`cargo build --locked -p dgc-cli --bin dgc` が PASS。
  - Codex CLI 0.172.0 で、Task 4 と同じ隔離方法、使い捨て Git リポジトリ、`DGC_STATE_ROOT` を使用した。親子のモデルは `gpt-6-luna`。親の `dgc run --mcp` は既定の `workspace-write` モードで、試験用ラッパーが親にだけ `mcp_servers.dgc.required=true` と `default_tools_approval_mode="prompt"` を渡した。親の `create_agent` と `wait_agent` の 2 件を `dgc permit allow` で個別に許可した。子が 1 件作成され、`wait_agent` が `last_answer = "OK"` と `timed_out = false` を返し、親も `OK` を報告した。既定設定だけの試行ではツール一覧の取得まで進んだ。親子共通の試験設定を使った試行では承認と子の作成が成功し、子の起動は失敗した。2026-11-27 参照。[Codex 設定リファレンス](https://learn.chatgpt.com/docs/config-file/config-reference)
  - 一時デーモンの終了、ソケット消滅、子孫プロセス 0 件と一時ディレクトリの削除を確認した。作業フォルダに `task-5-*.log` を保存。macOS 実機は未検証。

- 2026-11-27 M6 Task 4（Linux、Rust 1.99.0、DONE_WITH_CONCERNS）
  - `cargo build --locked -p dgc-cli --bin dgc` と `cargo build --locked -p dgc-daemon --bin dgc-fake-provider` が PASS。`mktemp -d` 配下の個別の絶対 `DGC_STATE_ROOT`、設定、使い捨て Git リポジトリで手動検証した。実クライアントは既存の認証ファイルを読み取り専用で参照した。
  - 偽プロバイダの stdio クライアントから `dgc mcp --agent ID` を呼び、子の作成、待機、`last_answer = "OK"`、アーカイブを確認。深さ上限を 2 に設定し、上限での MCP 有効化と深さ 3 の作成、通常モードの親からの `bypassPermissions` 指定はいずれも `INVALID_PARAMS`（`-32602`）で拒否された。
  - Claude Code 2.1.332（`dgc run --provider claude --model haiku --mcp`、既定モード）: `server/discover` の `-32601` を受けて `initialize` に切り替わり、要求した `2025-11-25` が受理された。`tools/list`、`tools/call` の `create_agent` と `wait_agent` が成功し、子と親の回答は `OK`。`dgc permit ls` に出た `mcp__dgc__create_agent` 1 件と `mcp__dgc__wait_agent` 2 件を `dgc permit allow` で個別に許可した。3 件目の許可後、MCP のツール応答を一時ラッパーで保留して `dgc interrupt` を実行し、同じ要求 ID への `notifications/cancelled` を確認した。
  - Codex CLI 0.172.0（`dgc run --provider codex --model gpt-6-luna --mcp`、既定の `workspace-write`）: 最初から `initialize` で、要求した `2025-06-18` が受理された。`tools/list` は成功。ターン中に未対応の `mcpServer/elicitation/request` が 1 件発生し、`dgc permit ls` は 0 件、MCP 側の `tools/call` は 0 件、子の作成は 0 件だった。ツール承認の要否は未確認。親の終了後に `dgc interrupt` を 1 回試し終了コード 1。処理中の MCP 呼び出しがなく、キャンセル通知は未捕捉。
  - 全デーモンを停止し、ソケット消滅と子孫プロセス 0 件を確認。一時ディレクトリを削除し、対象プロセスの残存がないことを確認した。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 778 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）、`bash scripts/verify.sh msrv`（Rust 1.94.0）、`bash scripts/verify.sh tui-deps` が PASS。作業フォルダに `task-4-verify-*.log` を保存。macOS 実機は未検証。

- 2026-11-27 M6 Task 3 レビュー対応（Linux、Rust 1.99.0）
  - 120 列の TUI で `[auto]` と `[mcp]` が付いた子のタイトルと親 ID が欠けるケース、および `ls` の行末が `depth=N` にならないケースを RED/GREEN で確認した。不正な親リンクと最大深さの回帰テストは、修正前から 2 件 PASS。
  - `bash scripts/verify.sh test tui::` 282 件、`cargo test --locked -p dgc-cli --test agent_cli` 21 件、`cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 778 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）、`bash scripts/verify.sh tui-deps` が PASS。
  - 一時状態ルートと偽 Claude で 120×18 の tmux 画面を再記録し、親をアーカイブした後も子のタイトル、`[mcp]`、選択を確認した。[画面記録](m6-tui-screen.txt)
  - 作業フォルダに `task-3-fix1-{red,green,verify}-*.log` を保存。実プロバイダでの MCP 通信と macOS 実機は未検証。

- 2026-11-27 M6 Task 3（Linux、Rust 1.99.0）
  - `bash scripts/verify.sh test <テスト名>` で指定 6 テストと TUI のプロファイル選択テストの RED/GREEN を確認した。親のアーカイブ後に TUI で ID の末尾が切れるケースを追加し、表示幅 120 列と 136 列で再検証した。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 774 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログ、Python 40 件）、`bash scripts/verify.sh tui-deps` が PASS。
  - 偽 Claude と一時状態ルートで `tmux capture-pane -p`（120×18）を実行し、親・子・孫、子の `[mcp]`、親のアーカイブ後の ID 注記と子の選択保持を記録した。初回の画面は作業フォルダの `task-3-verify-tmux.log` を参照。
  - 実プロバイダでの MCP 通信と macOS 実機は未検証。作業フォルダに `task-3-{red,green,verify}-*.log` を保存。

- 2026-11-27 M6 Task 2 レビュー対応（Linux、Rust 1.99.0）
  - MCP で待機中の応答と EOF、フレーム処理、ツールエラー、逆方向の履歴取得、購読順と一覧 RPC に関する回帰を修正前に確認した。Codex の 330 秒と逆方向カーソルの未対応も RED で確認した。
  - `cargo test --locked -p dgc-cli --test mcp` 19 件、`cargo test --locked -p dgc-daemon --test codex_adapter` 30 件、`cargo test --locked -p dgc-daemon --test agent_manager events_` 2 件、`bash scripts/verify.sh test wait_duration_clamps_above_300_seconds` 1 件が PASS。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 766 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログチェック、Python 40 件）が PASS。ログは `task-2-fix1-{red,green,verify}-*.log`。実プロバイダと macOS 実機は未検証。

- 2026-11-27 M6 Task 2（Linux、Rust 1.99.0）
  - `cargo build --locked -p dgc-daemon --bin dgc-fake-provider` 後、`cargo test --locked -p dgc-cli --test mcp` は実装前に 12 件失敗、実装後に 12 件 PASS。テストは一時状態ルート内で実デーモンと偽プロバイダを使用。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、警告なしの Clippy、Rust 757 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログチェック、Python 40 件）が PASS。
  - 実プロバイダとの MCP 通信と macOS 実機は未検証。作業フォルダに `task-2-{red,green,verify}-*.log` を保存。

- 2026-11-27 M6 Task 1 レビュー対応（Linux、Rust 1.99.0）
  - `cargo test --locked -p dgc-daemon --test agent_manager mcp_` と `cargo test --locked -p dgc-daemon --lib mcp_unavailable_executable_reports_invalid_state` で、未解決の相対パスと従来の状態メッセージを RED で確認。
  - `cargo test --locked -p dgc-daemon --test agent_manager --test claude_adapter --test codex_adapter --test server` は 139 件 PASS。実行ファイルの専用エラーを検証する単体テストも PASS。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、Clippy、Rust 745 件）、`bash scripts/verify.sh guidance`（ガイダンス、機密ログチェック、Python 40 件）が PASS。作業フォルダに `task-1-fix1-{red,green,verify}-*.log` を保存。

- 2026-11-27 M6 Task 1（Linux、Rust 1.99.0）
  - `cargo test --locked -p dgc-daemon --test agent_manager --test claude_adapter --test codex_adapter --test server` は、実装前に型とフィールドの未定義で RED、実装後に 137 件 PASS。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、Clippy、Rust 742 件）、`bash scripts/verify.sh guidance`（リンク、機密ログチェック、Python 40 件）、`bash scripts/verify.sh tui-deps` が PASS。
  - Codex 0.172.0 の `mcp list` は認証情報なしの設定読み取りで PASS。実プロバイダとの MCP 接続と macOS 実機テストは未実行。ログは作業フォルダの `task-1-{red,green,verify}-*.log`。

- 2026-11-27 M5 Linux CI（62c6dfd）: 子が親から継承した TERM ハンドラを解除する前に TERM を受け、親が `wait` 中に猶予切れで SIGKILL された。子自身が `exec` 後に改行付き PID を公開するようテストを修正。dash の負荷試験で shutdown と stop は各 2/200 → 0/200、archive と SIGKILL の検証は各 0/200 → 0/200。トレース付きでは archive も 1/200 → 0/200。Rust 1.99.0 の `verify.sh rust`（732件）と `verify.sh guidance`（Python 40件）が PASS。macOS 実機は未検証。

- 2026-11-27 M5 macOS PTY 修正（Linux、Rust 1.99.0）: `cargo test --locked -p dgc-cli --test script_cli`（11件）、`cargo fmt --all`、`bash scripts/verify.sh rust`（732件）、`bash scripts/verify.sh guidance`（Python 40件）、`cargo check --locked --workspace --all-targets --target aarch64-apple-darwin` が PASS。macOS 実機のテストは未実行。

- 2026-11-27 M5 最終修正（Linux、Rust 1.99.0）
  - `cargo test --locked -p dgc-cli --test schedule_cli` 7件、`--test script_cli` 11件、`cargo test --locked -p dgc-daemon --test schedule` 25件、`--test script` 21件が PASS。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、Clippy、Rust 732件）、`bash scripts/verify.sh guidance`（リンク、機密ログチェック、Python 40件）、
    `bash scripts/verify.sh tui-deps`、`bash scripts/verify.sh msrv`（Rust 1.94.0）が PASS。
  - 実プロバイダと macOS での検証は未実行。作業フォルダに `final-fix-red-*.log`、`final-fix-green-*.log`、`final-fix-verify-*.log` を保存。

- 2026-11-27 M5 Task 6（Linux、Rust 1.99.0、手動確認の時刻は JST）
  - `cargo build --locked -p dgc-cli -p dgc-daemon --bins` は PASS。偽プロバイダと実 Claude は別々の一時 git リポジトリと `DGC_STATE_ROOT`、作業用 `config.toml` で実施。
  - `dgc schedule create --cron '* * * * *' … --max-runs 1` は 16:37:06 に `started` が1件。`dgc schedule show` は `runs: 1/1`、`state: ended`。
    `dgc logs --json` で `turn_completed` 1件と `idle` → `stopped` を確認。
  - 権限要求を返す偽シナリオの初回実行は 16:37:06 に `waiting_permission` となり、`dgc permit ls` に要求が表示された。
    次回の 16:38:06 に `dgc schedule show` は `skipped previous_run_active` を表示し、実行回数は1、同じエージェントの権限待ちが続いた。
  - `dgc daemon stop` で 16:38:07.027 に停止し、174.973秒待って 16:41:02 に同じ状態から `dgc daemon run` で再起動。
    16:39:00 の予定時刻から122秒経過しており、`dgc schedule show --json` は `missed` 1件、`runs: 0`、`last_agent_id: null`、次回 16:42 を返した。
  - idle の偽エージェントに `dgc heartbeat create AGENT --cron '* * * * *' --max-runs 1 heartbeat` を登録。
    シナリオは `heartbeat.jsonl` の作業用コピーを使い、末尾に合成の成功結果ステップを1件追加した。
    16:37:06 に `dgc heartbeat show` が `sent` を表示し、対象ログの `user_message`（`queue`）、2回目の `turn_completed`、`idle` を確認。
  - 16:36:06 に `dgc script trust --workspace WS --yes` → `dgc script start tick --workspace WS`。
    `dgc script logs tick --workspace WS --follow` は `m5 script boot`、`m5 tick 1`、`m5 tick 2` を配信し、16:36:08 に `dgc script stop tick --workspace WS` 後、終了コード0。
    `dgc.json` の整形だけを変えると `script ls` は `trust: changed`、再度の `script start` は `script_untrusted` と終了コード1。
  - 実 Claude Code 2.1.332 は `claude auth status` が `loggedIn: true`。
    `dgc schedule create --cron '0 0 1 1 *' --workspace WS --provider claude --model haiku --max-runs 1 'Reply with the single word OK.'` で 2027-01-01 00:00 を指定し、既定の `manual` と `auto_approve: false` を確認。
    16:37:12 に `dgc schedule run ID` を1回実行し、16:37:13 に `OK`、`turn_completed` 1件、`idle` → `stopped` を観測。
    `claude_path` は `--safe-mode --no-session-persistence --tools ''` を付ける作業用ラッパースクリプトに設定した。
    実 CLI のツール呼び出しは0件で、実 CLI に対する権限要求の中継は未検証。
  - `script trust`、`start`、`stop`、`logs --follow` の `--json` がいずれも終了コード1で拒否されたため、README の Quick start を修正し、スクリプト系で `--json` を受け付けるのは `script ls` と記載した。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（fmt、Clippy、Rust 723件）、`bash scripts/verify.sh guidance`（機密ログチェック、Python 40件）、
    `bash scripts/verify.sh msrv`（Rust 1.94.0）、`bash scripts/verify.sh tui-deps` はすべて PASS。
  - `dgc daemon stop` と `script stop` で停止し、試験用プロセスの残存0件と一時ディレクトリの削除を確認した。
    コマンド、タイムスタンプ、出力は作業フォルダの `task-6-manual-*.log`、自動検証は `task-6-verify-*.log` に保存。必須検証のブロックは0件。macOS は未実行。

- 2026-11-27 M5 Task 5（Linux、Rust 1.99.0）
  - `cargo test --locked -p dgc-cli --test script_cli` は `script` サブコマンド未登録で 7 件 FAIL、実装後は 7 件 PASS。`bash scripts/verify.sh test script_` は 18 件 PASS。
  - 擬似端末で確認プロンプト、既定の拒否、確認中にファイルが変わった場合の拒否、明示の承認を確認。デーモン切断時の `--follow` は 1 行を表示し非 0 で終了した。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（Clippy、Rust 723 件）、`bash scripts/verify.sh guidance`（機密ログチェック、Python 40 件）は PASS。macOS と実プロバイダは未検証。

- 2026-11-27 M5 Task 4 レビュー修正（Linux、Rust 1.99.0）
  - RED は `cargo test --locked -p dgc-daemon --test script --test server` で script 7 件、`cargo test --locked -p dgc-daemon --test server script_rpcs_round_trip` で RPC 1 件が期待どおり FAIL。
  - GREEN は `cargo test --locked -p dgc-daemon --test script --test server` で 51 件 PASS。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（Clippy、Rust 716 件）、`bash scripts/verify.sh guidance`（機密ログチェック、Python 40 件）は PASS。macOS と実プロバイダは未検証。

- 2026-11-27 M5 Task 4（Linux、Rust 1.99.0）
  - RED は `cargo test --locked -p dgc-daemon --test script` でスクリプトモジュールと RPC 型の未定義によるコンパイルエラー。
    変更前のコードでは `cargo test --locked -p dgc-daemon --test server script_rpcs_round_trip` が `script.list` 未登録で FAIL。
  - `bash scripts/verify.sh test script_file_parses_and_rejects_unknown_keys_bad_names_and_limits` は 1 件 PASS。
    `cargo test --locked -p dgc-daemon --test script --test server --test workspace --test process` は 97 件 PASS。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（Clippy、Rust 711 件）、`bash scripts/verify.sh guidance`（機密ログチェック、Python 40 件）は PASS。
  - macOS と実プロバイダは未検証。

- 2026-11-27 M5 Task 3（Linux、Rust 1.99.0）
  - `cargo build --locked -p dgc-daemon --bin dgc-fake-provider` は PASS。続く `cargo test --locked -p dgc-cli --test schedule_cli` は未登録の CLI で 6 件 FAIL、実装後は 6 件 PASS。
  - `bash scripts/verify.sh test schedule` は 28 件 PASS。`cargo fmt --all`、`bash scripts/verify.sh rust`（Clippy、Rust 695 件）、`bash scripts/verify.sh guidance`（Python 40 件）は PASS。
  - ヘルプの全サブコマンドと `--provider` / `--profile` の排他を確認。実プロバイダと macOS は未検証。

- 2026-11-27 M5 Task 2 レビュー修正（Linux、Rust 1.99.0）
  - RED は `cargo test --locked -p dgc-daemon --test schedule` で 7 件 FAIL、対応するアクターの送信テストも `stopped` で FAIL。
    120 秒の境界と権限待ち heartbeat のテストは修正前から PASS。
  - GREEN は `cargo test --locked -p dgc-daemon --test schedule --test agent_manager --test server` の 100 件が PASS。
    `cargo fmt --all`、`bash scripts/verify.sh rust`（Clippy、Rust 689 件）、`bash scripts/verify.sh guidance`（Python 40 件）が PASS。
  - 実プロバイダと macOS は未検証。

- 2026-11-27 M5 Task 2（Linux、Rust 1.99.0）
  - RED は新しいスケジュール型・Store API の未実装でコンパイルエラー、`schedule.create` はメソッド未登録、v2 の hello は誤って成功。
  - `bash scripts/verify.sh test schedule` は 21 件 PASS。`cargo test --locked -p dgc-daemon --test schedule --test store --test server --test agent_manager` は 117 件 PASS。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（Clippy、Rust 681 件）、`bash scripts/verify.sh guidance`（Python 40 件）、
    `python3 -I scripts/check-sensitive-logging.py` は PASS。初回の全体テストでは既存の偽プロバイダのバージョン検出が 1 回失敗し、単独と全体の再実行で PASS。
  - 実プロバイダと macOS は未検証。

- 2026-11-27 M5 Task 1 レビュー修正（Linux、Rust 1.99.0）
  - `bash scripts/verify.sh test schedule::` は RED で日・曜日の `*/2` の2件が FAIL、既存10件が PASS。修正後は12件が PASS。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（Clippy、Rust 661 件）、`bash scripts/verify.sh guidance`（Python 40 件）が PASS。macOS は未検証。

- 2026-11-27 M5 Task 1（Linux、Rust 1.99.0）
  - RED の `bash scripts/verify.sh test schedule::` は未実装の型と関数でコンパイルエラー。GREEN は新規 10 件 PASS。
  - 固定の時刻を先に変換しない場合、`bash scripts/verify.sh test system_clock_selects_same_repeated_time_after_other_conversions` は同じ壁時計時刻に別の Unix 秒を返して FAIL。修正後は GREEN の 10 件に含めて確認。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（Clippy、Rust 659 件）、`bash scripts/verify.sh guidance`（Python 40 件）が PASS。macOS は未検証。

- 2026-11-27 M4 最終レビュー修正（Linux、Rust 1.99.0）
  - RED で Claude の追加使用の誤検知と合成回答の誤分類、両方の hello 不一致、旧デーモンの停止エラー、完了済み回答の欠落、
    アダプタ確認前のログ読み取りを再現した。GREEN で偽デーモンへの `SIGTERM` による停止と、空きロックの古い PID への送信拒否を確認した。
  - 偽プロバイダをビルドし、`cargo test --locked` で `claude_adapter` 22 件、`agent_manager` 45 件、`server` 28 件、
    `dgc-client` 14 件、`daemon_cli` 10 件、`agent_cli` 17 件、`tui_backend` 158 件が PASS。
    `verify.sh test` の名前フィルタは `server` が 7 件で、残り 5 名は 0 件で終了コード 2。対象の全件は上記の直接指定で検証した。
  - `cargo fmt --all`、`bash scripts/verify.sh rust`（Clippy、Rust 649 件）、`guidance`（Python 40 件）、
    `tui-deps`、`msrv`（Rust 1.94.0）が PASS。実プロバイダで追加使用したターンと macOS は未検証。

- 2026-11-26 M4 Task 5 受け入れ（Linux、Rust 1.99.0）:
  - 合成シナリオ PASS。`profile ls`、CLI と TUI の通常・自動承認プロファイル起動、警告、上限時の提案と読み取り専用プレビューを確認。
    `H` のプレビュー後にファイルを追加すると作成が止まり、再確認後に偽 Codex が同じワークスペースで 1 ターンを完了した。
    TUI 起動前の上限イベントは、対象の履歴を読むまでツリーに `⇄` が出ない。[画面記録](m4-tui-screen.txt)の 3・4 を参照。
  - 実機 Claude Code 2.1.332 / Haiku（`manual`）PASS。短い計算を 1 ターンで完了し、idle に戻った。
  - 実機 Codex CLI 0.172.0 / GPT-6 Luna（既定モード）PASS。`dgc handoff ID --to codex --model gpt-6-luna --follow` で、
    同じワークスペースで前回答を使って 1 ターンを完了した。両ターンで権限要求は発生しなかった。上限到達の検知は合成シナリオで確認した。
  - `cargo fmt --all --check`、`bash scripts/verify.sh rust`（Clippy、Rust 641 件）、`guidance`（Python 40 件）、
    `msrv`（Rust 1.94.0）、`tui-deps` PASS。macOS は未検証。

- 2026-11-26 M4 Task 4 レビュー修正（Linux、Rust 1.99.0）:
  - RED で古いプレビューによる新規作成、回答の欠落、100 KiB の最初の指示の拒否、Git の色と失敗名、未オープンのログの読み取りの待機、起動失敗の報告遅延を再現。
  - GREEN は `agent_manager` 43 件、`claude_adapter` 20 件、`server` 28 件、`tui::` 138 件。
    偽プロバイダのビルド後の `agent_cli` 17 件と `tui_backend` 158 件も通過。
  - フォーマット、4 crate の全機能と全ターゲットの Clippy、`verify.sh rust`（641 件）、`guidance`、`tui-deps` PASS。
    tmux でプレビュー後にファイルを作ると起動を拒否し、更新されたプレビューを確認してから偽 Codex が同じワークスペースで応答することを確認。
    実プロバイダと macOS は未検証。詳細は Task 4 の作業レポートに追記。

- 2026-11-26 M4 Task 4（Linux、Rust 1.99.0）:
  - RED: `agent.handoff` が未定義。CLI は未登録のサブコマンドと上限提案の欠落で 2 件失敗し、TUI の対象 4 件と履歴からの提案テストも失敗。
  - GREEN: `cargo test --locked -p dgc-daemon --test agent_manager --test events_log` 50 件、
    `cargo test --locked -p dgc-cli --bin dgc tui::` 137 件、偽プロバイダのビルド後の
    `cargo test --locked -p dgc-cli --test agent_cli --test tui_backend` 174 件 PASS。
  - `cargo fmt --all`、4 crate の全ターゲット・全機能の Clippy、`bash scripts/verify.sh rust`（631 件）、
    `guidance`、`tui-deps` PASS。既存のデーモン再起動テストは全体実行で一度ソケット待ちで失敗し、単独実行と続く全体実行では通過。
  - 112×32 の tmux で合成 HTTP 429 の CLI と TUI の提案、読み取り専用プレビュー、自動承認の赤い警告、
    通常モードの偽 Codex が同じワークスペースでターンを完了することを確認。端末記録は Task 4 の作業レポートを参照。
    実プロバイダと macOS は未検証。

- 2026-11-26 M4 Task 3（Linux、Rust 1.99.0）:
  - RED: 新規の 7 テストが、設定の `profiles` キー、CLI の `--profile`、フォームを開いたときの一覧要求が未実装のため失敗。
  - GREEN: `cargo test --locked -p dgc-daemon --test store --test server --test agent_manager` で計 80 件、
    `cargo test --locked -p dgc-cli --bin dgc tui::` で 133 件、偽プロバイダのビルド後の
    `cargo test --locked -p dgc-cli --test agent_cli` で 14 件 PASS。
  - `cargo fmt --all`、4 crate の全ターゲット・全機能の Clippy、`bash scripts/verify.sh rust`（612 件）、
    `guidance`、`tui-deps` PASS。
  - tmux でプロファイルを選んだ直後の赤い警告、通常プロファイルへの切り替え、偽プロバイダによる応答を確認。
    端末記録とテスト出力は Task 3 の作業レポートを参照。実プロバイダと macOS での確認は未実施。

- 2026-11-26 M4 Task 2 レビュー修正（Linux、Rust 1.99.0）:
  - RED: Claude の警告、両プロバイダの未正規化の理由、Codex の再試行エラーとリセット時刻の選択を再現。
    通常の通知を誤検知させる一時的な変更で、記録済みの Claude resume と Codex steer のアサーションが失敗することも確認。
  - GREEN: `cargo test --locked -p dgc-daemon --test claude_adapter --test codex_adapter` で Claude 20 件、Codex 28 件 PASS。
    `cargo fmt --all`、4 crate の全ターゲット・全機能の Clippy、`bash scripts/verify.sh rust`（604 件）、`guidance` PASS。

- 2026-11-26 M4 Task 2（Linux、Rust 1.99.0）:
  - RED: `cargo test --locked -p dgc-daemon --test claude_adapter --test codex_adapter --no-fail-fast` で
    上限イベントが生成されず Claude 3 件、Codex 4 件が失敗。通常通知を無視するテストは通過。
  - GREEN: `cargo test --locked -p dgc-daemon --test claude_adapter --test codex_adapter` で Claude 18 件、Codex 25 件 PASS。
  - `cargo fmt --all`、`cargo clippy --locked -p dgc-protocol -p dgc-daemon -p dgc-client -p dgc-cli --all-targets --all-features -- -D warnings`、
    `bash scripts/verify.sh rust`（599 件）、`guidance` PASS。
  - Claude Code 2.1.332 の記録と Codex CLI 0.172.0 の app-server 生成スキーマを根拠に、上限到達は合成シナリオで検証。
    実プロバイダの上限到達は未観測。macOS での確認は未実施。

- 2026-11-26 M4 Task 1（Linux、Rust 1.99.0）:
  - RED: 末尾読み取り API の未定義、RPC での `tail` 無視、起動失敗後の `queue.json` 不在、TUI の末尾要求不在・送信モード残留・
    スナップショット重複、CLI の `--tail` 未定義を確認。
  - GREEN: `cargo test --locked -p dgc-daemon --test events_log` 14 件、`--test agent_manager` 29 件、
    `cargo test --locked -p dgc-cli --bin dgc tui::` 132 件、偽プロバイダをビルド後の
    `cargo test --locked -p dgc-cli --test agent_cli --test tui_backend` 164 件 PASS。
  - `cargo fmt --all`、`cargo clippy --locked -p dgc-protocol -p dgc-daemon -p dgc-client -p dgc-cli --all-targets --all-features -- -D warnings`、
    `bash scripts/verify.sh rust`（590 件）、`guidance`、`tui-deps` PASS。
  - 隔離した状態ディレクトリと偽プロバイダを使い、tmux で履歴の表示、steer 送信後の queue 復帰、ライブ応答を記録。
    同じ応答が `logs --tail 2 --follow` に連続した seq で届くことを確認。端末記録と RED/GREEN の出力は Task 1 の作業レポートを参照。
    実プロバイダと macOS での確認は未実施。

- 2026-11-25 M0 Task 1（Linux）:
  - `python3 -m unittest ... test_development_checks.py`: 新テスト 2 件が RED → 実装後 50 件 PASS。
  - `cargo test -p dgc-cli`: `dgc_next_reports_its_name_and_version` RED → PASS。
  - `cargo run --bin dgc -- --version` → `doge-code 0.1.0`、`cargo run -p dgc-cli --bin dgc-next -- --version` → `dgc-next 0.1.0`。
  - `cargo tree -p dgc-daemon` に sea-orm/reqwest/tree-sitter なし。
  - `verify.sh guidance`: PASS（192 tests）。`verify.sh msrv`（1.94.0）: PASS。`verify.sh tui-deps`: PASS。
  - `verify.sh rust`（固定ツールチェーン 1.99.0）: fmt PASS、clippy PASS、test は旧 `src/` の 3 件が失敗
    （`--no-fail-fast` で 2443 passed / 3 failed）。M0 は `src/` を変更していないので、この変更が原因ではない:
    - `utils::tests::test_is_git_repository_without_git_dir`、`test_get_git_repository_root_without_git`:
      この端末に空の `/tmp/.git` ディレクトリがあり（11-25 16:32 作成、本作業とは無関係、削除していない）、
      `env::temp_dir()` から親を辿ると git リポジトリと判定される。環境要因。
    - `logging::tests::retention_bounds_reserve_active_runs_and_preserve_unmanaged_files`: 全体並列実行時のみ失敗、
      単独では 3/3 PASS。既存の不安定テスト。
  - 環境の注意: この端末の PATH 上の `cargo` は stable 1.100 で、`rust-toolchain.toml` の 1.99.0 ではない。
    1.100 の clippy は旧 `src/execution/policy.rs:463` を警告する（CI の 1.99.0 では出ない）。
    検証は `PATH=$HOME/.rustup/toolchains/1.99.0-x86_64-unknown-linux-gnu/bin:$PATH` を付けて実行する。
  - 最終レビュー（別エージェント）: 判定「修正後マージ可」。Important 1 件（`docs/ai/workflow.md` の
    Rust ゲートのコマンド記述に `--workspace` が無い）を修正し、`check-agent-guidance.py` に
    `check_workflow_doc` を追加して再発を防止（`test_workflow_doc_lists_wrapper_rust_commands` RED→GREEN、
    `verify.sh guidance` PASS 193 tests）。Minor は下の「保留中の小さな改善」に記録。

- 2026-11-25 M1 Task 1（Linux、固定ツールチェーン 1.99.0）:
  - `cargo test --locked -p dgc-protocol`: 実装前は未定義型で RED（compile error）→ 28 件 PASS。
    `verify.sh test` はテスト名で絞るため `dgc_protocol` では単体テスト（`ids::tests::...`）に一致しない。
    crate 単位は `cargo test -p dgc-protocol` を使い、`verify.sh test <テスト名>` の動作も確認した。
  - `cargo clippy --locked -p dgc-protocol -p dgc-daemon -p dgc-client -p dgc-cli --all-targets --all-features -- -D warnings`: clean。
- 2026-11-25 M1 Task 2（Linux、固定ツールチェーン 1.99.0）:
  - `cargo test --locked -p dgc-daemon --test store`: 実装前はモジュール未定義で RED（compile error）→ 22 件 PASS。
    `verify.sh test store`: PASS（106 executed）。`cargo test --locked -p dgc-protocol -p dgc-daemon -p dgc-client -p dgc-cli`: PASS。
  - `cargo clippy --locked -p dgc-protocol -p dgc-daemon -p dgc-client -p dgc-cli --all-targets --all-features -- -D warnings`: clean。
  - 修正後: `list_skips_unreadable_entries` が RED（list が Err）→ 実装後 23 件 PASS、clippy clean、`verify.sh test store` PASS。
  - 未検証: 他ユーザー所有ディレクトリの拒否（root なしでは再現できない）。
- 2026-11-25 M1 Task 3（Linux、固定ツールチェーン 1.99.0）:
  - `cargo test --locked -p dgc-daemon --test events_log`: 実装前はモジュール未定義で RED（compile error）→ 10 件 PASS。
    `cargo test --locked -p dgc-daemon --lib time`: 5 件 PASS。clippy clean。
    注: `verify.sh test events_log` はファイル名ではなくテスト名で絞るため 0 件で拒否される（`verify.sh test rotation_keeps` は PASS）。
- 2026-11-25 M1 Task 4（Linux、固定ツールチェーン 1.99.0）:
  - `cargo test --locked -p dgc-daemon --test process`: 実装前は未定義型で RED（compile error）→ 14 件 PASS（5 回連続 PASS）。
    ミューテーション確認: `finish` の残存グループへの SIGKILL を外すと `terminate_kills_descendants_that_outlive_the_leader` が FAIL。
    `verify.sh test terminate_kills_grandchildren`: PASS。clippy clean、新 crate 全テスト PASS。
    注: この端末の `/bin/sh` は bash。TERM を無視する子孫のテストは trap 設定後に pid を出力する（SIGTERM との競合回避）。
- 2026-11-25 M1 Task 5（Linux、固定ツールチェーン 1.99.0）:
  - `cargo test --locked -p dgc-daemon --test server`: 実装前は `run_daemon` / `DaemonError` 未定義で RED（compile error）→ 18 件 PASS（5 回連続 PASS）。
    `cargo test --locked -p dgc-daemon --lib`: 15 件 PASS（`server::tests` 6 件）。clippy clean、新 crate 全テスト PASS。
    `verify.sh test shutdown_removes_socket_file`: PASS。
  - 未検証: 他 UID のピア拒否（別ユーザーで接続できないため。`peer_cred` と `geteuid` の比較コードのみ）。
- 2026-11-25 M1 Task 6（Linux、固定ツールチェーン 1.99.0）:
  - `cargo test --locked -p dgc-cli --test daemon_cli`: 実装前は `daemon` サブコマンド未定義で 7 件 FAIL（RED）→ 7 件 PASS（8 回連続 PASS、
    終了後に `dgc-next` プロセス残存なし）。`cargo test --locked -p dgc-client`: 12 件 PASS（偽サーバーによる単体、実デーモンとの往復を含む）。
  - 未検証: `subscribe` の実デーモンでの動作（サーバー側 `subscribe` は Task 13。偽サーバーでの単体のみ）。
    `daemon stop` のロック待ちは、待たない版でもテストが通る（競合が速すぎて再現しない）ため、ミューテーションでは検出できない。
- 2026-11-25 M1 Task 7（Linux、固定ツールチェーン 1.99.0）:
  - `cargo test --locked -p dgc-daemon --test workspace`: 実装前は `dgc_daemon::workspace` 未定義で RED（compile error）→ 26 件 PASS。
    `--lib`（`is_managed_path`、名前規則、タイムアウト kill ほか `workspace::tests` 15 件、`handlers::tests` 4 件）PASS。
    `cargo test --locked -p dgc-cli --test workspace_cli`: 3 件 PASS。新 crate 全テストを 3 回連続 PASS、終了後に `dgc-next` 残存なし。
    clippy（`-D warnings`）clean。`verify.sh test archive_removes_owned_worktree`: PASS。
  - ミューテーション確認: `is_managed_path` を常に true にすると `archive_refuses_{path_outside_managed_dir,traversal_path,symlink_escape}`
    が FAIL、archive の `owned` 条件を外すと `archive_keeps_unowned_directory_inside_managed_dir` が FAIL。
  - 注: `repo_key` は仕様どおり uuid v7 の先頭 12 桁（ミリ秒タイムスタンプ部）なので、同名ディレクトリのプロジェクトを同一ミリ秒に
    作ると衝突しうる（実用上は無視できる）。→ 下の修正で末尾 12 桁に変更。
- 2026-11-25 M1 Task 7 修正 1（Linux、1.99.0）: `cargo test --locked -p dgc-daemon --test workspace` 29 件 PASS、
  `--lib workspace` 15 件 PASS、`-p dgc-cli --test workspace_cli` 3 件 PASS、clippy clean。ミューテーション（ブランチを無条件に
  削除）で新テスト 3 件が FAIL。

- 2026-11-25 M1 Task 8（Linux、固定ツールチェーン 1.99.0）:
  - `cargo test --locked -p dgc-daemon --test agent_manager`: 実装前は `dgc_daemon::agent` / `dgc_daemon::provider` 未定義で
    RED（compile error）→ 15 件 PASS（5 回連続 PASS）。新 crate 全テスト PASS、clippy（`-D warnings`）clean。
    `verify.sh test queue_is_drained_after_turn`: PASS（`verify.sh test agent_manager` はテスト名で絞るため 0 件で拒否される）。
  - ミューテーション確認: resume で `resume_session_id` を渡さない → `resume_uses_provider_session_id` FAIL、interrupt で保留権限を
    cancel しない → `interrupt_cancels_pending_permissions` FAIL、failed 時に queue を消す → `crash_marks_failed_and_keeps_queue` FAIL。

- 2026-11-25 M1 Task 8 修正 1（Linux、1.99.0）: `cargo test --locked -p dgc-daemon --test agent_manager` 20 件 PASS（5 回連続）、
  `--lib` 34 件 PASS、新 crate 全テスト PASS、clippy clean。ミューテーション: interrupt 後の読み切りを外す →
  `stale_turn_completed_after_interrupt_is_ignored` と `stale_permission_request_after_interrupt_is_dropped` が FAIL、
  timeout を外す → `wedged_interrupt_fails_agent_and_archive_succeeds` と `hung_start_fails_agent` が FAIL、
  `biased;` を外す → `buffered_turn_completed_is_applied_before_a_later_command` が FAIL。

- 2026-11-25 M1 Task 9（Linux、手動記録。Rust 変更なし）: Claude Code 2.1.332（`--model haiku`）で 8 ターン、Codex 0.172.0
  （`gpt-6-luna`、`effort: low`）で 9 ターンを使い捨て git リポジトリ上で記録。自動承認系 mode は不使用。permission_deny /
  file_change_decline で hello.txt が作られないこと、allow / accept で作られることを確認。記録後 `pgrep -af 'claude -p|codex app-server'`
  で記録器が起動したプロセスが残っていないことを確認（残っていたのは記録前から動いていたユーザーの Codex 常駐デーモンのみ）。
  フィクスチャをユーザー名・メール・`sk-`・`Bearer`・`/home/<実ユーザー>`・組織名・プラン名で grep し該当なし。

- 2026-11-25 M1 Task 11（Linux）: `cargo fmt --all`、clippy（新 crate 4 つ、`--all-targets --all-features -D warnings`）clean。
  `cargo test --locked -p dgc-daemon --test claude_adapter` 11 件 PASS（15 回連続 PASS）、`verify.sh test claude_` PASS、
  新 crate 全テスト PASS。ミューテーション: 中断後の result 破棄を外す → `claude_interrupt` が FAIL、deny 文言を変える →
  `claude_permission_deny` が FAIL（偽プロバイダの差分が stderr に出る）。
- 2026-11-25 M1 Task 11 修正 1（Linux）: 中断で result が来ない場合の対策後、`claude_adapter` 14 件 PASS（15 回連続 PASS）、
  `--test agent_manager` 20 件 PASS、新 crate 全テスト 221 件 PASS、fmt/clippy clean。RED: 修正前のアダプタで
  `claude_interrupt_when_idle_sends_nothing` と `claude_interrupt_without_result_does_not_swallow_next_turn` が FAIL。
  ミューテーション: 未回答の権限要求への deny ループを外す → `claude_interrupt_denies_pending_permission` が FAIL、
  `system/init` での破棄解除を外す → `..._without_result_...` が FAIL、アイドル時の送信省略を外す → `..._when_idle_...` が FAIL。
- 2026-11-25 M1 Task 12（Linux、固定ツールチェーン 1.99.0）: `cargo test --locked -p dgc-daemon --test codex_adapter`: 実装前は
  `dgc_daemon::provider::codex` 未定義で RED（compile error）→ 16 件 PASS（15 回連続 PASS）。`verify.sh test codex_`: PASS（16 executed）。
  新 crate 全テスト PASS、`cargo fmt --all`、clippy（新 crate 4 つ、`--all-targets --all-features -D warnings`）clean。
  ミューテーション: Deny を常に `cancel` → `codex_file_change_decline` FAIL、中断ターンの抑止を外す → interrupt 系 3 件 FAIL、
  `expectedTurnId` を変える → `codex_steer_uses_expected_turn_id` FAIL、`excludeTurns:false` → `codex_resume_calls_thread_resume` FAIL、
  新 item 開始時の旧 item の flush を外す → steer テスト FAIL、未回答承認の cancel を外す → `codex_interrupt_cancels_pending_approval` FAIL、
  エラーコードを -32600 にする → `codex_unknown_server_request_is_rejected` FAIL。
  未検出（記録に該当する並びが無い）: 使用量のターン id 照合、interrupt への -32600 応答（ターンが先に終わった競合）、steer の競合時の false。
- 2026-11-25 M1 Task 12 修正 1（Linux、1.99.0）: steer への -32600 が `turn/completed` より先に来た場合に Err になっていたのを
  `Ok(false)` に修正。合成シナリオ `steer_rejected_turn_ended`（steer と interrupt に -32600、その後で遅れた `turn/completed`、
  steer 文を新ターンとして開始）で `codex_steer_rejected_on_ended_turn_returns_false` と
  `codex_manager_steer_on_ended_turn_sends_new_turn`（behavior=Steer → `InterruptedAndSent`、failed にならず idle、TurnCompleted は 1 件）が
  修正前に FAIL（`turn/steer request failed (-32600)`）→ 修正後 PASS。`--test codex_adapter` 18 件 PASS（10 回連続）、
  `--test agent_manager` 20 件 PASS、`verify.sh test codex_` PASS（18 executed）、fmt/clippy clean。interrupt への -32600 経路も
  このシナリオで通るようになった。
- 2026-11-25 M1 Task 13（Linux、固定ツールチェーン 1.99.0）: RED: `cargo test --locked -p dgc-cli --test agent_cli` 8 件 FAIL
  （`run` 等が未定義で exit 2、`providers: []`）、`cargo test --locked -p dgc-daemon --test server` の追加 4 件 FAIL
  （`unknown method: agent.create`）。GREEN: `--test agent_cli` 8 件 PASS、`--test server` 22 件 PASS（各 10 回連続 PASS）、
  `dgc-daemon --lib` 40 件 PASS（resolve / handlers の単体テストを含む）。`verify.sh test permit_allow_unblocks_agent` PASS（1 executed）、
  `verify.sh test lagged_subscriber` PASS（1 executed）（`verify.sh test agent_cli` はテスト名に一致しないため 0 件として拒否される）。
  新 crate 全テスト PASS、`cargo fmt --all`、clippy（新 crate 4 つ、`--all-targets --all-features -D warnings`）clean。
  ミューテーション: `lagged` 送信を外す → `lagged_subscriber_receives_lagged_notice` FAIL、workspace archive でのエージェント archive の
  絞り込みを壊す → `archive_workspace_archives_agents` FAIL。`subscribe` 応答より前に通知が出ないこと（`release` のゲート）の RED は
  current_thread / multi_thread のどちらでも再現できなかった（応答のキュー投入が backfill の読み出しより常に先に終わる）。
  回帰検出用のアサーションだけ `subscribe_backfills_then_streams_live` に置いた。
- 2026-11-25 M1 Task 13 修正 1（Linux、1.99.0）: 新テスト `slow_provider_probe_does_not_break_autostart`（`--version` が 6 秒 sleep する
  claude、空の PATH）: 修正前は「ソケットが 3 秒以内に現れない」で FAIL（修正前でも status 自体は 5.05 秒付近で辛うじて成功する競合だったため、
  ソケット出現の早さで判定）→ 修正後 PASS（約 5 秒、claude は path あり・version null・tested false）。`--test agent_cli` 9 件、
  `--test daemon_cli` 7 件、`dgc-daemon --test server` 22 件、`-p dgc-client` 12 件、`dgc-daemon --lib` 41 件（echo 上限の単体テスト追加）PASS、
  新 crate 全テスト 261 件 PASS、fmt / clippy（新 crate 4 つ、`-D warnings`）clean。

- 2026-11-25 M1 Task 14 受け入れ（Linux、Claude Code 2.1.332 `--model haiku`、codex-cli 0.172.0 `gpt-6-luna`、固定ツールチェーン 1.99.0）。
  手動確認は TDD の対象外（実 CLI の観察）。`DGC_STATE_ROOT` を作業用ディレクトリ配下に置き、使い捨て git リポジトリ 2 つ（README とファイル 1 つ）で
  実行。自動承認系 mode は不使用、Codex は `--mode untrusted`。プロバイダのターンは Claude 約 12、Codex 約 12（中断を含む）。
  Codex に "mini" は無く（`codex debug models` は luna/terra/sol/astra 系のみ）、Task 9 と同じ最小の `gpt-6-luna` を使った。
  `DGC_STATE_ROOT` を長いパスにするとソケットが `sockaddr_un` の上限を超え `I/O error: path must be shorter than SUN_LEN` で起動できない
  （`/tmp/dgc14` の短い symlink で回避。下の保留中に記録）。
  - A. 主要フロー（本文は記録しない）:

    | 手順 | Claude | Codex |
    |---|---|---|
    | project add → `workspace create --worktree --branch dgc-accept-<p>` | PASS | PASS |
    | `run --follow`（権限要求）→ 別呼び出しの `permit ls` / `permit allow` | PASS（Write の file_change 要求、許可後 hello.txt 作成・idle） | PASS（command 要求、許可後 hello.txt 作成・idle） |
    | `send --behavior queue`（実行中のターンに送る） | PASS（`queued`、ターン終了後に自動送信され 2 ターン目完了） | PASS（同左） |
    | `interrupt`（実行中） | PASS（`interrupted`、idle） | PASS（idle） |
    | `daemon stop` → `daemon start` → `resume` → 追加ターン | PASS（stopped → starting → idle、直前の会話内容を覚えている） | PASS（stopped → starting → idle、追加ターン完了） |
    | `archive` → `workspace archive` | PASS（worktree ディレクトリと `dgc-accept-claude` ブランチが消え、`git worktree list` は本体のみ） | PASS（同左） |

    `run --follow` の終了コードは背景実行のため取得していない（出力は idle で終了）。`daemon stop` 後に dgc が起動した `claude` / `codex app-server`
    は残らなかった（残っていたのは作業前からあるユーザー自身の Claude セッションと Codex 常駐デーモンのみ）。
  - B. 保留していた手動確認:

    | 項目 | 結果 | 観察 |
    |---|---|---|
    | Claude: send 直後（ターン開始前）の interrupt | PASS | idle になり、warn `interrupted a turn that had not started` が出た。次のターンは通常どおり完了し TurnCompleted は 1 件 |
    | Claude: interrupt 直後に `send --behavior interrupt` | PASS | idle 後の送信は `sent`、実行中への送信は `interrupted_and_sent`。どちらも次のターンが完了し TurnCompleted は 1 件 |
    | Codex: 承認待ち中に interrupt（cancel → `turn/interrupt`） | PASS | `tool error: declined`、権限は `cancelled`、idle。ファイルは作られず、保留権限なし |
    | Codex: `permit deny` | PASS | 提示された決定は `accept` / `acceptWithExecpolicyAmendment` / `cancel`（`decline` は無い）ので cancel を送る。`declined`、ターン完了、idle、ファイル無し |
    | Codex: `permit allow --session` | PASS（縮退） | `acceptForSession` は提示されず `accept` にフォールバック（記録は `allow_for_session`）。同じセッションの次のコマンドは再び承認を求めた |
    | Codex: `untrusted` で作った agent の resume で policy が保たれるか | PASS | daemon 再起動と resume の後でもコマンドが承認待ちになった（承認なしで実行されない） |

  - C. ソケットと状態ファイル: ソケット 0600（`run/` は 0700）、`state/` `agents/` `projects/` `workspaces/` `data/` は 0700、
    `daemon.lock` `daemon.log` と agent / project / workspace の json、`events.jsonl`、`queue.json` はすべて 0600。
    `ss -ltnp` / `ss -lunp` にデーモンの pid は無く、`ss -lxp` に `daemon.sock` の LISTEN のみ。`daemon.log`（22 行）に作業中のプロンプト語は 0 件。
  - D. 全体検証（固定ツールチェーン 1.99.0）:

    | コマンド | 結果 |
    |---|---|
    | `cargo fmt --all` | 差分なし |
    | `bash scripts/verify.sh rust` | fmt PASS、clippy PASS、test は旧 `src/` の既知の不安定テスト 1 件で FAIL（`logging::tests::retention_bounds_reserve_active_runs_and_preserve_unmanaged_files`、2398 passed / 1 failed。この時点で後続のテスト実行は止まる） |
    | `cargo test --locked --workspace --no-fail-fast --config 'env.TMPDIR.value="/var/tmp"' --config 'env.TMPDIR.force=true' -- --test-threads=1` | PASS（2706 passed / 0 failed。stray `/tmp/.git` と並列の不安定を避けた） |
    | `bash scripts/verify.sh guidance` | PASS（193 tests） |
    | `bash scripts/verify.sh msrv`（1.94.0） | PASS |

- 2026-11-26 M1 最終レビュー修正（Linux、固定ツールチェーン 1.99.0）: 8 項目を TDD で修正（各項目の RED/GREEN は
  `.superpowers/sdd/2026-11-25-orchestrator-m1-daemon/final-fix-report.md`）。最終確認:
    | コマンド | 結果 |
    |---|---|
    | `cargo fmt --all --check` | 差分なし |
    | `cargo clippy --locked -p dgc-protocol -p dgc-daemon -p dgc-client -p dgc-cli --all-targets --all-features -- -D warnings` | PASS |
    | `cargo test --locked -p dgc-protocol -p dgc-daemon -p dgc-client -p dgc-cli`（2 回） | 2 回とも PASS（295 passed / 0 failed） |
    | `bash scripts/verify.sh guidance` | PASS（193 tests） |
  旧 `src/` の全体テストと実 CLI での手動確認（Codex の `item/permissions/requestApproval` は実機未記録）は未実施。
- 2026-11-26 M2 Task 1（固定ツールチェーン 1.99.0）。RED: `cargo test --locked -p dgc-daemon --test agent_manager` が新規 4 テスト
  と更新した `create_runs_initial_prompt_then_idle` で FAIL（TurnStarted 欠落、ハンドル 103 件）。GREEN 後:
    | コマンド | 結果 |
    |---|---|
    | `cargo test --locked -p dgc-daemon --test agent_manager` | PASS（27 passed） |
    | `cargo test --locked -p dgc-daemon --test server` | PASS（23 passed、変更なし） |
    | `cargo test --locked -p dgc-cli --test agent_cli` | PASS（12 passed、変更なし） |
    | `cargo fmt --all --check` | 差分なし |
    | `cargo clippy --locked -p dgc-protocol -p dgc-daemon -p dgc-client -p dgc-cli --all-targets --all-features -- -D warnings` | PASS |
- 2026-11-26 M2 Task 2（固定ツールチェーン 1.99.0）。実装を先に書いたため RED は `update` を空 Vec 返しのスタブにして確認
  （35/39 が FAIL。残り 4 件は `update` に依存しない input/tree の 3 件と空振りで通る 1 件）、実装に戻して GREEN:
    | コマンド | 結果 |
    |---|---|
    | `cargo test --locked -p dgc-cli --bin dgc-next tui::` | PASS（39 passed） |
    | `cargo fmt --all --check` | 差分なし |
    | `cargo clippy --locked -p dgc-protocol -p dgc-daemon -p dgc-client -p dgc-cli --all-targets --all-features -- -D warnings` | PASS |
- 2026-11-26 M2 Task 2 レビュー修正（固定ツールチェーン 1.99.0）。新規テストを先に書き、現行コードで RED を確認（13 件が実行時 FAIL、
  `generation` 系は未実装でコンパイルエラー 23 件、API だけ足すと 18 件 FAIL、世代カウンタだけで 17 件 FAIL）してから実装:
    | コマンド | 結果 |
    |---|---|
    | `cargo test --locked -p dgc-cli --bin dgc-next tui::` | PASS（61 passed） |
    | `cargo fmt --all --check` | 差分なし |
    | `cargo clippy --locked -p dgc-protocol -p dgc-daemon -p dgc-client -p dgc-cli --all-targets --all-features -- -D warnings` | PASS |
- 2026-11-26 M2 Task 3（固定ツールチェーン 1.99.0）。テストを先に書き（`render` は何も描かないスタブ）、RED: `cargo test --locked -p dgc-cli
  --bin dgc-next tui::render` が 16 件すべて FAIL（0 passed / 16 failed、バッファが空）。実装後 GREEN:
    | コマンド | 結果 |
    |---|---|
    | `cargo test --locked -p dgc-cli --bin dgc-next tui::render` | PASS（17 passed） |
    | `cargo test --locked -p dgc-cli --bin dgc-next tui::` | PASS（78 passed） |
    | `cargo fmt --all --check` | 差分なし |
    | `cargo clippy --locked -p dgc-protocol -p dgc-daemon -p dgc-client -p dgc-cli --all-targets --all-features -- -D warnings` | PASS |
    | `bash scripts/verify.sh tui-deps` | PASS |
    | `bash scripts/verify.sh msrv` | PASS（rustup run 1.94.0 cargo check --locked --workspace --all-targets --all-features） |
- 2026-11-26 M2 Task 3 レビュー修正（固定ツールチェーン 1.99.0）。新規テストを先に書き、旧コードで RED（10 件が FAIL: 未読の要求に a/s が通る、
  Resize で有効/無効にならない、End で中間を飛ばして許可できる、スクロール表示なし、小端末でフッタ欠落、長い title でフッタ欠落、`↪` なし、
  短縮警告なし、`⚠\u{fe0f}` が 40 個中 24 個しか描画されない）。実装後:
    | コマンド | 結果 |
    |---|---|
    | `cargo test --locked -p dgc-cli --bin dgc-next tui::` | PASS（89 passed） |
    | `cargo fmt --all --check` | 差分なし |
    | `cargo clippy --locked -p dgc-protocol -p dgc-daemon -p dgc-client -p dgc-cli --all-targets --all-features -- -D warnings` | PASS |
    | `bash scripts/verify.sh msrv` | PASS |
- 2026-11-26 M2 Task 3 レビュー修正 2（固定ツールチェーン 1.99.0）。新規テストを先に書き、旧コードで RED（4 件 FAIL: 行が ratatui の描画幅より広い、
  19〜24 桁でテキストが描かれないのに a が通る、行頭 `↪` が画面に出る、レイアウト不変条件）。実装後:
    | コマンド | 結果 |
    |---|---|
    | `cargo test --locked -p dgc-cli --bin dgc-next tui::` | PASS（94 passed） |
    | `cargo fmt --all --check` | 差分なし |
    | `cargo clippy --locked -p dgc-protocol -p dgc-daemon -p dgc-client -p dgc-cli --all-targets --all-features -- -D warnings` | PASS |
    | `bash scripts/verify.sh msrv` | PASS |

- 2026-11-26 M2 Task 4（固定ツールチェーン 1.99.0）。テストを先に書き RED を確認: `cargo test --locked -p dgc-client --lib
  dropping_the_subscription` が FAIL（5 s 待っても接続が閉じない）。`cargo test --locked -p dgc-cli --bin dgc-next tui::` と `--test tui_backend`
  は未実装 API でコンパイルエラー（`Backend`/`Runtime`/`run_loop`/`key_input`/`tick_interval`/`TerminalGuard` など）。API を入れた後
  `PERMISSION_ARM_TICKS = 2` のまま 2 件 FAIL（500 ms を満たさない）。実装後 GREEN。加えて故意の改変で該当テストが落ちることを確認
  （サイズ同期を外す、描画時の補正を外す、短いページを done 扱い、再接続で spawn、Resubscribe を無視）:
    | コマンド | 結果 |
    |---|---|
    | `cargo test --locked -p dgc-cli --bin dgc-next tui::` | PASS（104 passed） |
    | `cargo test --locked -p dgc-cli --test tui_backend` | PASS（117 passed = 新規 7 + 取り込んだ単体テスト。5 回連続 PASS、デーモン・偽プロバイダの残存なし） |
    | `cargo test --locked -p dgc-cli -p dgc-client` | PASS（dgc-next 110、agent_cli 12、daemon_cli 7、tui_backend 117、version 1、workspace_cli 3、dgc-client 13） |
    | `cargo fmt --all --check` | 差分なし |
    | `cargo clippy --locked -p dgc-protocol -p dgc-daemon -p dgc-client -p dgc-cli --all-targets --all-features -- -D warnings` | PASS |
    | `bash scripts/verify.sh msrv` | PASS（dgc-client の Cargo.toml を変更したため） |
    | `bash scripts/verify.sh guidance` | PASS（193 tests） |
- 2026-11-26 M2 Task 4 レビュー修正（固定ツールチェーン 1.99.0）。新規テストを先に書き RED を確認: `growing_the_terminal_rearms_the_permission_dialog`
  が FAIL（リサイズ前に打った `a` が `permission.respond` を送る）。`backend_reports_a_snapshot_it_cannot_load` と
  `backend_gives_up_on_a_daemon_that_does_not_answer` は `start_with_timeout` 未実装でコンパイルエラー、タイムアウトを無視するスタブでは
  どちらも 30 s 待ってもイベントが来ず FAIL。実装後:
    | コマンド | 結果 |
    |---|---|
    | `cargo test --locked -p dgc-cli --bin dgc-next tui::` | PASS（105 passed） |
    | `cargo test --locked -p dgc-cli --test tui_backend` | PASS（120 passed、6 回連続、残存プロセスなし） |
    | `cargo test --locked -p dgc-cli` / `-p dgc-client` | PASS |
    | `cargo fmt --all --check` | 差分なし |
    | `cargo clippy --locked -p dgc-protocol -p dgc-daemon -p dgc-client -p dgc-cli --all-targets --all-features -- -D warnings` | PASS |
    | `bash scripts/verify.sh msrv` | PASS（dgc-cli の Cargo.toml を変更したため） |
- 2026-11-26 M2 Task 5 受け入れ（Linux、固定ツールチェーン 1.99.0）。手動確認なので TDD は適用しない。コードは変更していない。
  Step 1（偽プロバイダ、PASS）: tmux（`-L dgcm2`、120x32）の実 pty で `dgc-next tui` を操作。`claude_path` は `dgc-fake-provider` を実行する
  ラッパー（手書きの合成シナリオ。長い複数行 Bash 権限要求 43 行 → allow → ターン継続 → queue/interrupt/steer の各送信に対応）。使い捨て git
  リポジトリ、スクラッチの `DGC_STATE_ROOT`。画面は `docs/orchestrator/m2-tui-screen.txt`（19 枚）。確認できたこと:
  空のツリー（`w` はプロジェクト未選択で `select a project first`）、`w` でローカルと worktree ワークスペース作成、`n` でエージェント作成、
  権限ダイアログ（開いた直後の `a` は無視 = `keys enabled shortly`、未スクロールの `a` は無視、↓/End で全行が一度見えた後の `a` は許可）、
  ストリーム（許可・ツール結果・応答・turn completed）、`i` で入力、送信 3 モード（idle への queue = sent、実行中の queue 2 件、steer、
  interrupt。steer/interrupt で `queued message discarded` と `user (steer)` / `user (interrupt)` がストリームに出る）、Input フォーカスの権限ヒント
  （ダイアログは自動で開かず、Esc 後 `p` で再表示）、`A` の確認ダイアログ、60x20 の狭い端末、`q` で終了しエージェントは running のまま、
  再起動後にツリーとストリームが再表示、TUI を開いたまま `daemon stop` → ステータスバーに `daemon disconnected: ...retrying every second`、
  `daemon start` → 自動再接続し、エージェントは stopped 表示。バグは見つからず。
  Step 2（実 Claude 2.1.332、`--model haiku`、`--mode manual`（自動承認ではない）、使い捨てリポジトリ、PASS）: TUI の `w` → `n`（model/mode/prompt を
  フォームに入力、プロンプトは hello.txt を Write ツールで作らせる短文）→ file_change の権限ダイアログが出た → `a` → `tool result` → `assistant: done` →
  `turn completed` → idle まで 1 ターン。観察: haiku は Write の絶対パスの途中の `/` を `-` に取り違え（`.../doge-code-e2584448...` のように）、
  リポジトリの外の別ディレクトリに hello.txt を作った（ダイアログがそのパスを表示していたので利用者は気付ける。dgc の不具合ではない）。
  後始末として、その余分なディレクトリを削除。TUI/デーモン/tmux は停止し、残存する `dgc-next`/`dgc-fake-provider`/`claude -p` なし。
  Step 3（固定ツールチェーン cargo/rustc 1.99.0）:
    | コマンド | 結果 |
    |---|---|
    | `cargo fmt --all` | 差分なし |
    | `cargo clippy --locked -p dgc-protocol -p dgc-daemon -p dgc-client -p dgc-cli --all-targets --all-features -- -D warnings` | PASS |
    | `bash scripts/verify.sh guidance` | PASS（193 tests） |
    | `bash scripts/verify.sh tui-deps` | PASS |
    | `bash scripts/verify.sh msrv` | PASS（1.94.0） |
    | `cargo test --locked --workspace --no-fail-fast --config 'env.TMPDIR.value="/var/tmp"' --config 'env.TMPDIR.force=true' -- --test-threads=1` | PASS（2972 passed / 0 failed / 0 ignored、残存プロセスなし） |
  README を書いた後に実行した。コミット後（21c110a）に `bash scripts/verify.sh guidance` を再実行して PASS（193 tests）。
- 2026-11-26 M2 Task 5 修正ラウンド 1（固定ツールチェーン 1.99.0）。レビュー指摘: (1) README が権限ダイアログを「要求全体を表示」と書いていた
  のを、実際の「dgc の 1 行 summary（Claude のファイル系ツールはパスのみで内容は出ない）」に直した。a/s は「summary 全体が画面に出た後」に有効、
  4 KiB 短縮は summary が不完全になる場合の 1 つ、と明記。(2) 入力欄の書きかけが全エージェントで共有され、別のエージェントに送られる不具合を修正
  （コントローラ裁定でバグ）。`AppState.drafts: HashMap<AgentId, LineEditor>` に他エージェントの下書きを退避し、`state.input` は常に
  `input_target` の下書き。ツリーでの選択変更（`settle`）と `i` で `bind_draft` が入れ替える。自動で開く権限ダイアログの空判定は
  選択中エージェント自身の下書き（`draft_is_empty`）。送信失敗時の復元も対象エージェントの下書きへ。入力欄の題に `→ <短縮 id> <title>`（`escape_line`、24 桁まで）を
  出し、別のエージェントを選んだツリーでは他人の下書きを表示しない。新規エージェントのフォームのプロンプトは `(required)` に変更。
  README の入力節、狭いツリーの文、初回接続だけデーモンを spawn する文を修正。
  RED（実装前、`cargo test --locked -p dgc-cli --bin dgc-next tui::`）: 105 passed / 3 failed。`a_draft_stays_with_its_agent`（a2 の入力に a1 の文字が残る）、
  `another_agents_draft_does_not_block_the_permission_dialog`（a2 の権限が開かない）、`input_title_names_the_target_and_hides_another_agents_draft`（題に対象がない）。
    | コマンド | 結果 |
    |---|---|
    | `cargo test --locked -p dgc-cli --bin dgc-next tui::` | PASS（108 passed） |
    | `cargo test --locked -p dgc-cli --test tui_backend` | PASS（123 passed、残存プロセスなし） |
    | `cargo clippy --locked -p dgc-protocol -p dgc-daemon -p dgc-client -p dgc-cli --all-targets --all-features -- -D warnings` | PASS |
    | `cargo fmt --all --check` | 差分なし |
    | `bash scripts/verify.sh guidance` | PASS（193 tests、PROGRESS 更新後に実行） |
- 2026-11-26 M2 最終レビュー修正 1〜6（固定ツールチェーン 1.99.0）。各項目でテストを先に書き RED を確認してから実装（詳細は
  `.superpowers/sdd/2026-11-26-orchestrator-m2-tui/final-fix-report.md`）。RED: (1) `backend_waits_a_second_before_reconnecting_after_a_lost_snapshot`
  が FAIL（2 s で 7206 回 Connected）。(2) 貼り付けを従来どおりキーとして再生するスタブで 8 件 FAIL（入力欄で `agent.send` 3 回・タブで steer、
  ツリーで `agent.interrupt` + 送信、権限ダイアログで `permission.respond` allow、archive 確認で `agent.archive`、フォームで `agent.create`、
  貼り付けた `q` で終了、bracketed paste 未有効、1 行化なし）。(3) `Status.notice` を設定しないスタブで 3 件 FAIL。(4) 5 件 FAIL（定期／`R` の
  `LoadSnapshot` なし、空ツリーの案内なし。重なった snapshot が権限を消すことは再現）。(5) 全呼び出しが読み取りの上限を使うスタブで
  `backend_gives_mutating_calls_longer_than_reads` が FAIL（`did not answer within 0.3 s`）。(6) 2 件 FAIL（Esc 後の作成成功で選択が新しい
  エージェント／ワークスペースに移る）。実装後:
    | コマンド | 結果 |
    |---|---|
    | `cargo fmt --all --check` | 差分なし |
    | `cargo clippy --locked -p dgc-protocol -p dgc-daemon -p dgc-client -p dgc-cli --all-targets --all-features -- -D warnings` | PASS |
    | `cargo test --locked -p dgc-cli --bin dgc-next tui::` | PASS（128 passed） |
    | `cargo test --locked -p dgc-cli --test tui_backend` | PASS（146 passed、2 回連続、残存プロセスなし） |
    | `cargo test --locked -p dgc-cli` | PASS |
    | `bash scripts/verify.sh guidance` | PASS（193 tests） |
    | `bash scripts/verify.sh tui-deps` | PASS |
  依存の追加・Cargo.lock の変化なし（bracketed paste は crossterm の既定 feature）。手動確認（tmux の実 pty、120x30、`$HOME/.cache` 下の
  使い捨て `DGC_STATE_ROOT`）: 空のツリーに `no projects — add one with:` / `dgc-next project add <path>` が出る。`tmux paste-buffer -p`（bracketed）で
  `q\nx\tA y\n` を貼り付けても TUI は終了せず何も起きない（打鍵の `q` では終了）。TUI を開いたまま別のシェルで `project add` すると、キーを押さずに
  約 6 s 後のツリーに出た。入力欄・フォームへの貼り付けは単体テストのみ（実エージェントでは未確認）。デーモンは `daemon stop` で停止、残存プロセスなし。
- 2026-11-26 M3 Task 1（Linux、固定ツールチェーン 1.99.0）:
  - RED（スクリプトのテストを先に更新、`python3 -m unittest discover -s scripts/tests -p 'test_*.py'`）: 177 tests、15 failures / 14 errors
    （msrv・check_ci・check-tui-deps が `manifest["package"]` を読む、macOS フィルタが旧名、ガイダンスが test-integrity を実行、
    skills 0 件・未追跡メモの扱い、CI の ripgrep、sensitive-logging の対象が旧 `src/`）。
  - GREEN: 同コマンドで 40 tests OK（旧評価ツールのテストは削除）。
  - `cargo build --workspace --offline` で Cargo.lock を更新（510 パッケージ削除、追加・版変更なし）。`cargo build --locked --workspace` PASS。
  - `cargo tree --workspace | rg -c "sea-orm|reqwest|tree-sitter|rmcp|axum"` → 0 件。`rg -n "dgc-next" crates scripts .github` → 0 件。
    `rg -n 'CARGO_BIN_EXE_dgc\b|CARGO_BIN_EXE_dgc"' crates` → dgc-cli のテスト 4 箇所。`target/debug/dgc --version` → `dgc 0.1.0`。
  - 各 crate 単独の `cargo check --locked -p <crate> --all-targets`: 4 crate とも PASS（ルートパッケージの feature 統合が無くなっても成立）。
    | コマンド | 結果 |
    |---|---|
    | `cargo fmt --all` → `bash scripts/verify.sh rust` | PASS（fmt、clippy `-D warnings`、test 576 executed。旧 `/tmp/.git` 由来・並列 flake の失敗は消えた） |
    | `bash scripts/verify.sh guidance` | PASS（40 tests） |
    | `bash scripts/verify.sh msrv` | PASS（rustup 1.94.0） |
    | `bash scripts/verify.sh tui-deps` | PASS（`dgc-cli` の crossterm 0.29 のみ） |
    | `bash scripts/verify.sh macos` | 環境で実行不可（Linux。wrapper が拒否） |
    | macOS の 6 フィルタを Linux で wrapper の `run_check` に通す | 全 PASS（process_group 1、terminate_ 4、socket 8、hello 5、autostart 3、tui:: 256 executed） |
- 2026-11-26 M3 Task 2（Linux、固定ツールチェーン 1.99.0）:
  - `cargo build --locked -p dgc-cli` → `target/debug/dgc --help` と全サブコマンドの help で README のコマンド・フラグを照合。
    `cargo install --debug --locked --path crates/dgc-cli --root <scratch>` → `dgc` だけがインストールされることを確認。
  - workflow.md の集中テストのコマンドを実行: `-p dgc-protocol` 36、`-p dgc-daemon --test store --test events_log` 35、`--test workspace` 37、
    `--test agent_manager --test claude_adapter --test codex_adapter` 61、`--test process --test server` 37、`-p dgc-client` 13、
    `-p dgc-cli --test agent_cli --test daemon_cli --test workspace_cli` 22（いずれも全 PASS）。
  - `rg -n "dgc-next|src/llm|src/features|FsTools|MutationReceipt|JobManager|RepoMap|dgc exec|mcp-server" README.md AGENTS.md docs/ai
    docs/orchestrator/m2-tui-screen.txt`（未追跡の `docs/ai/audit-2026-10-29.md` を除く）→ 0 件。
  - `bash scripts/verify.sh guidance` → PASS（ガイダンス検査、sensitive-logging、40 tests）。Rust のコードとビルド入力は変更していない。
- 2026-11-26 M3 Task 2 修正 1（Linux）:
  - RED: 作業ツリーに未追跡の `.claude/skills/foo/SKILL.md` を置くと `bash scripts/verify.sh guidance` が
    `.claude/skills/foo: stale or noncanonical skill entry` で FAIL（`git status` では `?? .claude/`、追跡され得る状態）。
    先に追加したテスト `test_local_agent_host_skills_are_not_guidance` は `check_guidance` 未定義で ERROR。
  - GREEN: unittest 37 tests OK（skills のテスト 4 件を削除、新テスト 1 件）。同じ `.claude/skills/foo` を置いて `verify.sh guidance`
    PASS（37 tests）、`git status --ignored` は `!! .claude/`。確認後に `.claude/` を削除。
  - `rg -n "dgc-next|src/llm|src/features|FsTools|MutationReceipt|JobManager|RepoMap|dgc exec|mcp-server" README.md AGENTS.md docs/ai`
    （未追跡の audit を除く）→ 0 件。`m2-tui-screen.txt` の `dgc-next` はキャプチャ 16 の画面行 1 件だけ。
- 2026-11-26 M3 Task 3 受け入れ（Linux、固定ツールチェーン 1.99.0、実プロバイダなし）:
  - インストール: `cargo install --locked --path crates/dgc-cli --root <scratch>/inst` → `inst/bin/dgc` のみ、`dgc --version` は `dgc 0.1.0`。
    `cargo build --locked -p dgc-daemon` で `dgc-fake-provider` を用意。`config.toml` の `claude_path` / `codex_path` を、`--version` に
    テスト済みバージョンを返し、それ以外は偽プロバイダ（`claude_turn.jsonl` / `codex_untrusted.jsonl`）を exec するラッパーに向けた。
    `DGC_STATE_ROOT` はソケット長の上限のため短いシンボリックリンク `/tmp/dgcm3`（スクラッチ配下を指す）。
  - README のクイックスタート順に、インストールした `dgc` で確認（使い捨ての git リポジトリ。初回コミットは `-c user.name=dgc -c user.email=dgc@example.invalid`）:
    | 手順 | 結果 |
    |---|---|
    | `dgc daemon status`（自動起動） | PASS: pid、protocol_version 1、claude 2.1.332 (tested)、codex 0.172.0 (tested)、終了コード 0 |
    | `dgc project add <repo>` | PASS: `prj_…  repo  <path>` を表示 |
    | `dgc workspace create --project … --worktree --branch dgc-m3` | PASS: `<worktrees>/repo-<id>/dgc-m3` に worktree、`ls` に active で出る |
    | `dgc run --follow "ping the fake"` | PASS: starting → user → turn started → running → assistant: pong → turn completed → idle、終了コード 0 |
    | `dgc ls` / `dgc logs ID` / `dgc show ID` | PASS: `idle` の 1 行、7 件のイベントが `--follow` の出力と一致、provider_session が出る |
    | `dgc workspace archive`（クリーン） | PASS: archived、worktree ディレクトリとブランチ dgc-m3 が消え、エージェントも archived |
    | `dgc workspace archive`（未追跡ファイルあり、2 つ目の worktree） | PASS（拒否）: 終了コード 1、`has uncommitted changes; archiving would delete them`（-32009）。ファイルとブランチ、エージェントは idle のまま |
    | `dgc workspace archive --force` | PASS: archived、worktree とブランチが消え、`git worktree list` はメインだけ |
    | `dgc tui`（tmux 専用ソケット、120x30） | PASS: 左ペインに `▾ repo` / `▾ ws local` / `○ claude tui check`（archived の worktree は出ない）、右に stream、下に入力欄、フッター `daemon ok · 1 agents · 0 waiting permission`。`q` で終了コード 0 |
    | `dgc daemon stop` | PASS: `daemon stopped`、終了コード 0 |
    終了後 `tmux kill-server`、`pgrep -af 'dgc daemon|dgc-fake|dgcm3|tmux'` は 0 件（残存プロセスなし、tmux ソケットファイルも削除）。dgc のバグは見つからなかった。
  - 全検証（固定ツールチェーン 1.99.0）:
    | コマンド | 結果 |
    |---|---|
    | `cargo fmt --all --check` | PASS |
    | `bash scripts/verify.sh rust`（標準設定） | PASS（fmt、clippy `-D warnings`、test 576 executed） |
    | `bash scripts/verify.sh guidance` | PASS（ガイダンス検査、sensitive-logging、37 tests） |
    | `bash scripts/verify.sh msrv` | PASS（rustup 1.94.0、`cargo check --locked --workspace --all-targets --all-features`） |
    | `bash scripts/verify.sh tui-deps` | PASS |
    | `bash scripts/verify.sh macos` | 環境で実行不可（Linux。Task 1 で 6 フィルタを Linux で確認済み） |

- 2026-11-26 M3 最終レビュー修正（Linux、固定ツールチェーン 1.99.0）。スクリプトの変更はテストを先に書いて RED を確認:
  `python3 -m unittest discover -s scripts/tests` が 1 FAIL（`test_macos_mode_runs_the_whole_workspace_test_suite`: 旧コードは 6 フィルタ）
  + 12 ERROR（`EXPECTED_CRATES` が未定義）。GREEN: 40 tests OK。
  | コマンド | 結果 |
  |---|---|
  | 旧 CLI 集中コマンド（`CARGO_TARGET_DIR` を空の scratch にして `cargo test --locked -p dgc-cli --test agent_cli`） | 再現: `dgc-fake-provider is missing`（`tests/common/mod.rs:22` の panic） |
  | 新コマンド（空の scratch target で `cargo build --locked -p dgc-daemon --bin dgc-fake-provider && cargo test --locked -p dgc-cli --test agent_cli --test daemon_cli --test workspace_cli`） | PASS（12 + 7 + 3 passed） |
  | `python3 scripts/check-sensitive-logging.py` | PASS（41 files、既存コードに誤検出なし） |
  | `bash scripts/verify.sh guidance` | PASS（40 tests） |
  | `TMPDIR=/var/tmp bash scripts/verify.sh rust` | PASS（fmt、clippy `-D warnings`、test 576 executed） |
  | `bash scripts/verify.sh macos` | 環境で実行不可（Linux）。コマンドは `cargo test --locked --workspace` に変更（unit test で確認） |

## M2 受け入れで見つかった小さな指摘（2026-11-26、修正は未着手）

M2 最終レビューで扱いを決める。（3 件目は修正ラウンド 1 でバグと裁定され修正済み。他は使い勝手の指摘。）
- （修正済み、M2 最終レビュー修正 3）実行中のエージェントへ queue で送ってもストリームにもステータスにも何も出ない（`RpcDone` の `queued` 結果を表示していない。
  メッセージは配送時か破棄時にイベントとして出る）。受理されたか分からない。ステータスバーに送信結果を出すようにした。
- （修正済み、修正ラウンド 1）新規エージェントのフォームのプロンプト欄が `(optional)` と表示されるのに空だと `prompt is required` だった。表示を `(required)` に変更。
- （修正済み、修正ラウンド 1。バグと裁定）入力欄の書きかけの文字がエージェント間で共有され、A 宛てに打った文字が B を選んで `i` → Enter で B に送られた
  （steer/interrupt モードでは B を中断する）。下書きをエージェントごとに持つようにした。
- （仕様どおり）`End` で末尾に跳んでも、先頭の画面と重なって全行が一度見えていれば `a`/`s` が有効になる。厳格な経路の検証は単体テストにある。

## 保留中の小さな改善

- M1 Task 14 受け入れ由来（すべて小さく、受け入れは通った。M2 前か M2 の最初に直す）:
  - `DGC_STATE_ROOT` 配下のソケットパス長は `DaemonPaths::under` で検査されず、長いと `path must be shorter than SUN_LEN` という
    原因の分かりにくい I/O エラーになる（XDG 経由は `SocketPathTooLong` で明示される）。（2026-12-02 解消）
  - `dgc-next logs ID | head` のようにパイプが閉じられると `println!` が panic する（Broken pipe）。（2026-12-02 解消）
  - 中断後、Claude の最後の `assistant_text`（final）が `state: idle` より後に記録される（順序が逆転して見える）。（2026-12-02 解消）
  - Claude の `turn started` イベントが出ない（README のイベント一覧には `turn started` がある。Codex も未観測）。
  - ユーザー送信の表示が idle への送信でも `user (queue)` になる（`behavior` の既定値が表示されるだけ）。
  - workspace archive 後に空の親ディレクトリ `<worktrees>/<repo>-<id>/` が残る。（2026-12-02 意図して保持。決定事項参照）
- （Task 14 で確認済み）M1 Task 11 / 12 由来の手動確認（Claude の send 直後の interrupt、Codex の承認待ち interrupt・deny・
  `allow --session`・resume 後の policy）は検証記録 B に記録。未検証で残るのは Codex の `thread/resume` の `excludeTurns:true`
  （コードは `true` を送る。記録 `resume_exclude_turns.jsonl` は resume 応答までで、その後のターンは未記録。2026-11-26 に
  「現状は `false`」の誤記を訂正）と、`decline` が提示される承認種別（コマンド承認では提示されなかった）のみ。
- （M3 で解決）M0 最終レビュー由来: `Cargo.toml` の `[workspace.package].rust-version` とルート `[package].rust-version`
  の一致を検査していない。M3 でルートの `[package]` がなくなり（仮想ワークスペース）、MSRV は `[workspace.package]` の 1 か所になった。
  `check_ci` はその値と CI の msrv ジョブ、rust-toolchain を照合する。
- M0 最終レビュー由来: `test_rust_and_test_modes_cover_workspace` は rust モードの clippy が
  消えても通る（空リストに `all`）。`assertTrue(clippy)` を足す。（2026-12-02 解消）
- M0 最終レビュー由来: `crates/dgc-cli/tests/version.rs` は版を直書き。`env!("CARGO_PKG_VERSION")` を使う。（2026-12-02 解消）
- M0 最終レビュー由来: `crates/dgc-protocol/Cargo.toml` 末尾の空行。
- 既存の CLI の `eprintln!` は stderr の読み端が閉じていると panic する（例 `2>&1 | head -0`）。保留。

## M1 レビューで保留した指摘と判断（2026-11-26、実行台帳から移記）

M1 はタスクごとのレビューと全体の最終レビューを通過した。以下は各レビューで Minor として保留した指摘と、
コントローラが下した判断の全量。M2 以降の計画時に、ここから優先度を付けて取り込む。

### 保留した Minor 指摘

- Task 1: minor (deferred): Response/Notification lack jsonrpc field (plan-mandated); limit_raw boundary test at exactly 64 KiB; PROGRESS.md list blank line
- Task 2: minor (deferred): file modes set via open(2) mode only (umask can make stricter, never looser); list_* order untested; post-rename dir fsync failure returns Err; write_atomic bare relative path; ensure_private_dir creates parents 0700; test gaps (symlink entry in list, dangling target, temp cleanup, events_max_bytes=0)
- Task 3: minor (deferred): corrupt-line warn repeats per read/open; open scans whole file（M4 Task 1 で解消）; 0600 not asserted on events.1.jsonl, pre-existing looser mode not tightened; oversized test doesn't assert fresh file
- Task 3: minor (deferred): size undercount after double fault (truncate fails then later write ok then fail+truncate ok); no test drives failure paths through append end to end
- Task 4: minor (deferred): line.clear() keeps 16 MiB capacity after a huge line; tokio macros feature only needed by tests; wait_gone counts zombies as alive (container pid1 flake risk)
- Task 5: minor (deferred): writer task outside JoinSet leaks after drain timeout; shutdown ignored if response send fails; no pre-hello timeout / connection cap; second_hello test doesn't assert INVALID_STATE code; responses_wait test relies on 50ms sleep; JoinError from connection task silently dropped
- Task 6: minor (deferred): test guard may miss a still-booting daemon after a failed run; VersionMismatch after spawn reported as SpawnTimeout; Client::call has no overall timeout (wedged daemon hangs CLI); dgc-cli uses tokio::sync without declaring `sync` feature (unification); missing tests (symlinked daemon.log, log 0600, id-0 error path, pending-notification overflow); pre-existing daemon.log mode not tightened; stop's lock probe can make a concurrent autostart lose
- Task 7: minor (deferred): missing project dir leaves workspace un-archivable → project never removable (consider re-grade at final review); worktree_requires_a_git_repository can't distinguish non-repo vs subdir and manager git inherits global config/hooks in tests; git timeout kills only git not its descendants; failed branch delete only warns (no response field)
- Task 7: minor (deferred): `git worktree list -z` needs git >= 2.36 (no fallback/doc; fails closed); locked worktree with missing dir makes archive fail permanently; lib test name says prefix but checks suffix
- Task 8: minor (deferred, consider re-grade at final review): unsupervised actor panic leaves live entry + leaked pending permissions until restart (adapter panics land here)（2026-12-02 解消）; queued items stall after interrupt; possible double send if save_queue fails after send; swallowed put_agent error in create cleanup; Shared::logs never evicts (fd growth; M2 Task 1 で解消); start failure drops initial prompt（M4 Task 1 で解消）; AGENTS_DIR duplicates Store constant; test gaps (race paths, failed queue-head send, archive during WaitingPermission（2026-12-02 解消）, Exited while Idle（2026-12-02 解消）, futures Send check missing interrupt/respond, slow_subscriber asserts page clamp only)
- Task 8: minor (deferred): biased select can starve commands under a flooding provider (fairness cap suggested); drain loop has no yield/bound (use len snapshot)（2026-12-02 解消）; no test for Exited during drain（2026-12-02 解消）; caller gets timeout error before stored state flips (≤5s)
- Task 9: minor (deferred): Codex command deny never recorded — Deny mapping on commands unexercised (ruling: cancel when decline not offered)
- Task 10: minor (deferred): tests hard-code sorted-key output (preserve_order unification risk); uncaptured ${name} in expect matches literally (should exit 2); capture line extra keys ignored; stdin read error treated as EOF; lossy UTF-8 on input
- Task 11: minor (deferred): deny sent before interrupt success known (manager leaves pending on interrupt Protocol error)（2026-12-02 解消、#191）; interrupt internal bound can exceed manager 30s with many pending permissions（2026-12-02 解消）; full event channel blocks control_response（2026-12-02 解消）; plan's verify.sh filter name
- Task 11: minor (deferred, consider re-grade at final review): idle-skip in interrupt() races reader delivery — TurnCompleted can arrive after interrupt returns (contract breach, sub-µs window, affects Steer→interrupt_and_send)（2026-12-02 解消）; init-reset relies on unrecorded "result1 before init2" ordering
- Task 11（#191 レビュー） Claude は中断失敗後にバッファに残った取消済み権限を再提示する（2026-12-02 解消）。
- Task 12: minor (deferred, consider re-grade at final review): interrupt failing with non-32600 error leaves agent Running (TurnCompleted already dropped)（2026-12-02 解消）; untested race paths (interrupt completed-then-32600（2026-12-02 合成テスト追加）, usage correlation by turn id) — testable with fake; chunked message with empty remainder emits no final:true; deltas/approvals without turnId stored under "" never cleared; duplicated process-session plumbing between claude.rs and codex.rs (codex.rs 1187 lines); timing-dependent quiet-period drains in tests
- Task 12: minor (deferred): steer fallback logs only debug (could hide a malformed steer); per-turn usage correlation untested
- Task 13: minor (deferred): lagged next_seq imprecise for live-only subscriptions; concurrent resume can leave an agent running in an archived workspace（2026-12-02 解消）; --version probe buffers unbounded stdout and kills only direct child (reuse process-group kill); missing tests (unsubscribe stops delivery, all-agents subscription, follow exit 1 on Failed / WaitingPermission continues); resolve.rs ETXTBSY flake risk（2026-12-02 解消）; idle subscription connections accumulate after lag
- Task 13: minor (deferred): non-autostart CLI calls during daemon startup block up to 15s then HelloTimeout; connect_or_spawn worst case can exceed SPAWN_WAIT; bind→chmod umask window (mitigated by 0700 dir; umask(0o177) around bind would harden)
- Task 14: minor (deferred): long DGC_STATE_ROOT → opaque SUN_LEN error (under() has no length check)（2026-12-02 解消）; `logs | head` panics on broken pipe（2026-12-02 解消）; Claude final assistant_text after interrupt recorded after state idle（2026-12-02 解消）; no TurnStarted event emitted though README lists it (M2 Task 1 で解消); idle sends print `user (queue)`; empty <repo>-<id> dir left after workspace archive（2026-12-02 意図して保持。決定事項参照）; run --follow exit code not captured in acceptance
- Task 14: minor (deferred): README lists `turn started` (never emitted; M2 Task 1 で emit するようになった) and omits `assistant (partial)` line; README socket fallback wording; systemd example lacks cgroup-stop note; C/D evidence summary-only, no-TCP check covers daemon pid only
- Task 14: minor (deferred): README "does not log prompt text" true for daemon.log but events.jsonl stores prompts too — wording should say so
- Task 14（再レビュー、保留）: Codex は `turn/completed` 行から生じるイベントのうち `TurnCompleted` だけを世代で照合する。同じ行から発行する部分テキストや失敗の `Error` は、チャネルが満杯で待たされると idle-skip 中断が返った後に発行され、次の `TurnStarted` より後の履歴に残る場合がある。エージェントの状態は変わらない。
- Final: minor (deferred): startup error loses stderr tail end when >4 KiB; restart loses pending permissions without permission_resolved{cancelled}（2026-12-02 解消）; Claude AllowForSession recorded as allow_for_session but sent as allow; daemon stop STOP_WAIT 5s < shutdown ~7.5s; Shared::logs never evicts (M2 Task 1 で解消); Task 11 idle-skip race（2026-12-02 解消）; Task 12 non-32600 interrupt failure leaves Running（2026-12-02 解消）; start failure drops initial prompt（M4 Task 1 で解消）
- Final: minor (deferred): create_workspace rollback uses branch -d (fresh branch can be left behind with --base other); structural test only matches os("--force")/os("-D") form; second archive check after agents archived can refuse (no loss); discard_queue save failure only warns; ToolCall.name / usage unbounded at source; pre-fix oversized legacy events end logs with an error; gitignored files removed by non-force archive (documented)

### コントローラの判断（Ruling）

- Ruling: execute on branch feat/orchestrator-m1 in the main checkout, no separate worktree — legacy crate rebuild cost; keeps PR #183 reviewable — cost if wrong: none beyond shared checkout
- Ruling R1: Task 5 dispatch is a concrete DaemonDispatcher struct (no trait), connection context type chosen by implementer; Tasks 7/13 extend it — spec §7 only fixes methods, not internal shape — cost if wrong: small refactor if a trait is needed later
- Ruling R2: Task 10 adds scenario line {"expect_args": [..]} asserting the given strings appear in argv in order — needed by Task 11 resume test and Codex start — cost if wrong: none
- Ruling R3: dgc-cli tests locate dgc-fake-provider as a sibling of env!("CARGO_BIN_EXE_dgc-next") (same target dir) and fail with an explicit "run with --workspace" message if absent — verify.sh always passes --workspace — cost if wrong: running `cargo test -p dgc-cli` alone fails those tests with a clear message
- Ruling R4: Task 5 TCP check compares socket inodes from /proc/self/fd against LISTEN inodes in /proc/self/net/tcp{,6} (Linux only) — makes the assertion about this process — cost if wrong: none
- Ruling R5: git-using tests set GIT_CEILING_DIRECTORIES to the tempdir's parent so a stray /tmp/.git cannot leak in — host artifact must not decide results — cost if wrong: none
- Task 1: Ruling: RED/GREEN via `cargo test -p dgc-protocol` instead of `verify.sh test dgc_protocol` — unit test names are module paths without the crate name, so the plan's filter matches zero tests — cost if wrong: none
- Task 2: Ruling: Store::list_* skips unreadable/unknown-version entries with tracing::warn (id + error kind only), get_* still errors — one corrupt file must not block listing/restore at startup; spec's 'reject unknown version' holds per entity — cost if wrong: silent skip hides a corrupt agent from lists (warn in daemon.log)
- Task 3: Ruling: EventLog::open takes agent_id (needed to stamp AgentEvent); adds time.rs now_rfc3339 (no chrono) — plan signature lacked agent id — cost if wrong: none
- Ruling: plan's `verify.sh test <file-name>` filters match test names not files — dispatches use `cargo test -p <crate> --test <file>` for RED/GREEN — cost if wrong: none
- Task 4: Ruling: accept wait() SIGKILLing leftover group members after leader exit — agent tools must not outlive the provider process; avoids signalling a recycled PGID from Drop — cost if wrong: a provider that deliberately daemonizes children within its group loses them
- Task 5: Ruling: run_daemon takes shutdown: watch::Sender<bool> (not Receiver) so the daemon.shutdown handler can trigger it; caller wires SIGTERM/SIGINT to the same sender — plan said Receiver but also requires daemon.shutdown to send true — cost if wrong: none
- Task 6: dispatched implementer ad6a947725b096eac (sonnet), BASE 70a168f; Ruling: autostart spawns 'daemon run' detached via setsid + log redirect (no double re-exec), DGC_LOG level without env-filter feature — keeps deps minimal — cost if wrong: none
- Task 6: Ruling: accept dgc-client → dgc-daemon (+libc) dependency — plan mandated Client::connect(&DaemonPaths) and the autostart spawn reuses ensure_private_dir; dgc-daemon has no heavy deps — cost if wrong: moving DaemonPaths/spawn helpers to a shared crate before phase B (remote client)
- Task 7: Ruling: list results are objects ({"projects":[..]}, {"workspaces":[..]}) not bare arrays; project/workspace Params types (ProjectAddParams{path}, ProjectRemoveParams{id}, WorkspaceListParams{project_id?}, WorkspaceArchiveParams{id}) added to dgc-protocol — Task 1 brief omitted them — cost if wrong: none
- Task 7: Ruling: repo_key uses LAST 12 hex of project uuid (random bits) instead of plan's first 12 (v7 timestamp) — plan defect, collision only caused failed creates/stuck archives — cost if wrong: none
- Task 8: Ruling: provider session calls bounded by PROVIDER_CALL_TIMEOUT=30s, start by 60s, timeout → fail() — reviewer fix proposal; values are controller's choice — cost if wrong: slow provider ops (e.g. heavy interrupt) marked failed; resumable
- Task 9: Ruling (→Task 12): Codex decision mapping uses the request's offered decisions: Deny → `decline` if offered else `cancel`; AllowForSession → `acceptForSession` if offered else `accept`; Allow → `accept` — command approvals offered only accept/acceptWithExecpolicyAmendment/cancel — cost if wrong: Deny on commands interrupts the turn (cancel) instead of continuing
- Task 9: Ruling (→Task 12/14): add Codex dgc mode `untrusted` (approvalPolicy "untrusted", sandbox "workspace-write", auto_approve=false); default stays workspace-write/on-request (Codex's own default: in-workspace commands run sandboxed without approval). Task 14's permit step uses --mode untrusted — needed to exercise command approval — cost if wrong: one more mode string
- Task 9: Ruling (→Task 11/12): M1 adapters do not emit RateLimited from routine per-reply rate-limit updates; only an explicit provider error/result indicating a limit was hit becomes RateLimited; routine updates are dropped (debug log, no content). Precise trigger deferred to M4 handoff work — values at an actual limit were never observed — cost if wrong: M4 handoff proposal fires late/never until refined
- Task 10: Ruling: Task 10 delivers the fake provider + scenario format + its own small test scenarios; adapter scenario files (derived from the Task 9 fixtures, with dgc-generated fields loosened) are authored in Tasks 11/12 because they depend on each adapter's exact outbound messages — plan put the conversion in Task 10 before the adapters exist — cost if wrong: none (same files, later task)
- Task 13: Ruling: bind before probing providers (and widen SPAWN_WAIT to 15s) rather than only enlarging the client wait — keeps the socket reachable regardless of provider binaries — cost if wrong: early clients wait in backlog during probe
- Final: Ruling: archive refuses when branch has commits beyond recorded base even if already merged into main (user decision as written) — user resolves with --force after merging; safest reading of "protect unmerged work" — cost if wrong: extra --force step after merges
- Final: Ruling: steer fallback (interrupt_and_send) also clears the queue — consistent with "interrupt clears the queue" — cost if wrong: a queued message is dropped when a steer falls back
- Final: Ruling: item 1 residual is load-bearing (directly violates the user's archive decision) — resumed the fixer for this one-line fix + test, verified by the controller running the named test rather than a second review round — cost if wrong: an unreviewed small diff in the archive path
- 2026-11-26 M1 最終: 修正の再レビュー後、残り 1 件（未追跡ファイル検出が git 設定に左右される）を 02ae35c で修正し、コントローラが該当テスト 2 件を実行して確認。ワークスペース全体を直列・TMPDIR=/var/tmp で 2742 passed / 0 failed、guidance PASS、msrv PASS（固定ツールチェーン 1.99.0）。

## M2 レビューで保留した指摘と判断（2026-11-26、実行台帳から移記）

M2 はタスクごとのレビューと全体の最終レビュー（修正の再レビューまで）を通過した。以下は保留した Minor 指摘と、コントローラの判断の全量。

### 保留した Minor 指摘

- Task 1: minor (deferred): steer-fallback TurnStarted untested; adjacency asserted only for initial prompt; LogCache eviction tests thin (held handle skip, >64 live, mark_not_live, stored-archive forget); EventLog::open (full scan) under global logs mutex on cold reopen stalls emits（M4 Task 1 で解消）; evict/mark_not_live O(n) per call
- Task 2: minor (deferred): pending-live overflow at 2000 drops all (restart load instead)（M4 Task 1 で解消）; single `unsent` slot can restore a possibly-sent message (double send); create-dialog success after Esc still jumps selection; Enter toggles collapse (brief says expand) — align README; selection fallback tests only next sibling; Tree::rows / agents_in_order duplicate filters
- Task 2: minor (deferred, re-grade at final): failed-send text restores into another agent's input (condition should be input_target == agent_id) — wrong-destination class; overlapping snapshot requests can still erase a fresh permission (count outstanding requests)（M4 Task 1 で解消）; permission id uniqueness assumption undocumented
- Task 3: minor (deferred): create-dialog WARNING pushed off in tiny terminals (Enter still works) — move it next to mode field; status bar error can push permission hint off-screen; no test for tree vertical overflow
- Task 3: minor (deferred): a single grapheme wider than 69 cols makes the dialog too_small at any size with an un-actionable "enlarge" message (fails safe); look-alike arrows (↳ ⤷ ⮡) not escaped; halfwidth render test doesn't guard N1 (layout test does)
- Task 4: minor (deferred): subtask panic treated as connection close (terminal restored by hook but loop keeps drawing on main screen) — treat JoinError::is_panic as fatal; input thread I/O error detail lost; draw stops after MAX_REDRAWS without final redraw; fixed sleeps in tests (1.5 s quit, 500 ms resubscribe); no backend-level test that Resubscribe closes old connection; effects queued just before quit dropped silently
- Task 4: minor (deferred): incompatible daemon → reconnect/snapshot-fail loop ~4 calls/s; 15 s timeout also hits slow healthy calls
- Task 5: minor (deferred, re-grade at final): input draft shared across agents → text typed for A can be sent to B (wrong-destination class); new-agent form labels prompt "(optional)" but requires it; queue send to running agent gives no feedback
- Task 5: minor (deferred): queue send to running agent gives no feedback (documented); failed send text dropped if user already typed new text; screen capture 1 caption mentions a message not captured; disconnected status bar truncates key hints
- Task 5: minor (deferred): drafts map never pruned (archived/removed agents' drafts stay); no tests for failed-send restore after selection change / draft kept when target archived
- Final: minor (deferred): reconnect race can skip part of the stream until reselect (display only); send mode global & sticky (interrupt persists across agents)（M4 Task 1 で解消）; history loaded from seq 0 each selection (O(n²) read_page, plan tail paging in protocol work)（M4 Task 1 で解消）; empty summary still allows a/s; auto-approve list duplicated vs daemon; single unsent slot; stream lines bounded by count not bytes
- Final: minor (deferred): periodic snapshots can pile up behind a slow daemon (pending expires at 5 s; merge queued LoadSnapshot)（M4 Task 1 で解消）; empty-tree hint shows before first snapshot / while disconnected; two creates in flight share RequestTag (first success can close the second form; error resets submitting → duplicate create); terminals without bracketed paste still replay keys (document); >1 MiB paste exceeds message limit (unchecked)

### コントローラの判断（Ruling）

- Ruling: none needed at pre-flight
- Task 1: Ruling: steer that falls back to interrupt_and_send records UserMessage{Steer} + TurnStarted — it really starts a new turn — cost if wrong: one extra marker in logs
- Task 2: dispatched implementer aead8da436e1389b1 (sonnet), BASE 10d07ff; Ruling: tui/mod.rs carries #![allow(dead_code)] until Task 4 wires it — keeps clippy -D warnings clean for an unwired module — cost if wrong: Task 4 must remove it
- Task 2: Ruling: accept post-hoc RED instead of discarding the code — the tests were shown to fail against a stub and the reviewer judges their strength; redoing costs a full re-implementation — cost if wrong: some tests may encode the implementation rather than the requirement
- Task 2: Ruling: permission dialog never auto-opens in Input focus (indicator instead) or over another dialog; opens via `p` or auto only in Tree focus with empty editor; decision keys ignored for 2 Ticks (≥500 ms) after any open/replacement — prevents typed text from approving unread commands — cost if wrong: half-second delay before answering
- Task 2: Ruling: when the selected agent disappears, Input focus stays with a "no target" state, text kept, no auto dialogs — cost if wrong: user must re-select before sending
- Task 2: Ruling: history loads carry a generation in Effect::LoadHistory / AppEvent::History; failed LoadHistory reported as History{events:[],done:true,generation} + status error — interface change carried to Task 4 — cost if wrong: none
- Task 3: Ruling: shared pure permission_layout used by render+update; Dialog::Permission gets scroll + seen_end; a/s only when armed && seen_end (d/Esc always); header 1 line, footer reserved first; "window too small" → a/s disabled; soft-wrap rows marked ↪ — the user must be able to read every line before allowing — cost if wrong: extra scrolling for long requests
- Task 3: Ruling: grapheme-width measurement folded into the fix (dropped graphemes alter the approved text) though reviewer graded Minor
- Task 3: Ruling: protocol 4 KiB summary cap is a known limitation — dialog shows a red "shortened by dgc — full command not shown" line; a/s still allowed after seen_end — cost if wrong: a >4 KiB request can be approved without full text (future: raise cap / show raw)
- Task 3: Ruling: accept stricter seen_end = every summary row has been on screen (End/Home only peek) — literal "last line visible" would let End enable a/s with the middle unread — cost if wrong: more scrolling
- Task 3: Ruling: fold N3 (escape U+21AA in summaries) into round 2 — same spoofing class as finding 3 — cost if wrong: none
- Task 4: dispatched implementer a596bdfa18caecc0c (opus), BASE 6f52669; Ruling: reconnects use plain connect (no respawn after user's daemon stop); first connect uses connect_or_spawn — cost if wrong: TUI won't auto-restart a stopped daemon
- Task 4: Ruling: fold Minor 1 (size change re-arms permission dialog) — same "approve unseen rows" class as Task 2/3 rulings — cost if wrong: extra 0.75 s after resize
- Task 4: Ruling: fold Minor 3 (15 s RPC timeout → Stop::Lost + RpcDone Err) — a wedged daemon otherwise freezes permission answers silently — cost if wrong: slow daemon ops (>15 s) reported as disconnect
- Task 5: Ruling: fix finding 3 in code (per-agent drafts + target shown in input title) rather than only disclose — wrong-destination sends can interrupt another agent — cost if wrong: small state-model change late in M2
- Task 5: Ruling: fold one-word "(optional)"→"(required)" label and README wording fixes into the round
- Final: Ruling: paste inserts into the focused editor only, newlines/tabs → spaces, ignored outside text fields — cost if wrong: multi-line messages flattened
- Final: Ruling: periodic snapshot every 5 s + R refresh + empty-tree hint — cost if wrong: small periodic load
- Final: Ruling: per-call timeouts (reads 15 s, mutating 90 s) folded in — prevents duplicate sends on slow healthy calls
- Final: Ruling: create success after Esc does not move selection (folded, wrong-target class)
- Final: fix wave done 8b24f22..b8795d7 (7 commits); Ruling: item 6 applied to workspace.create too (same class) — accepted

- 2026-11-26 M2 最終検証（固定ツールチェーン 1.99.0）: fmt / clippy -D warnings / ワークスペース全体のテスト（直列、TMPDIR=/var/tmp）3021 passed / 0 failed / guidance / tui-deps / msrv すべて PASS。

## M3 レビューで保留した指摘と判断（2026-11-26、実行台帳から移記）

M3 はタスクごとのレビューと全体の最終レビュー（修正の再レビューまで）を通過した。以下は保留した Minor 指摘と、コントローラの判断の全量。

### 保留した Minor 指摘

- Task 1: minor (deferred): sensitive-logging fails only if ALL scope entries missing (per-entry check stricter); scope could be crates/*/src at zero cost; macOS filters are name substrings covering ~5/13 process tests (run whole --test binaries instead); git-unavailable fallback untested; unstaged new docs skipped locally
- Task 2: minor (deferred): README "about 0.75 s" is really 0.5–0.75 s; AGENTS.md 133 lines vs ~120 target (accepted)
- Task 2: minor (deferred, consider at final): README:334 says prompts/output stored in events.jsonl (also queue.json + title); README:27 omits interrupt/shutdown cancel and provider-mode note
- Final: minor (deferred): README/AGENTS say daemon stop cancels pending requests "(answered deny or cancel)" — on stop the provider is terminated, only interrupt answers it (safety claim unaffected); workflow.md tui-deps sentence merged into macOS line (cosmetic); macOS full-workspace run only exercised in CI

### コントローラの判断（Ruling）

- Ruling: none at pre-flight
- Task 2: implementer DONE_WITH_CONCERNS 8b4b24d; Ruling: captured screen content must not be edited — restore capture 16's original 'dgc-next daemon start' line, keep the predates-rename note, exclude captures from the stale-name rg — records must reflect what was on screen — cost if wrong: one stale name in a historical capture
- Task 2: Ruling: fold Minor 3 (credentials wording: env inheritance; "not sent over the socket") and Minor 4 (remove .gitignore skills un-ignores — personal skills could become trackable — and the skills check/tests in check-agent-guidance) — security-wording and guidance debt left by this task — cost if wrong: none
- Final: Ruling: macOS mode runs the full workspace test suite (drop name filters) — platform coverage over speed — cost if wrong: longer macOS CI job
- Final: Ruling: sensitive-logging scope = all crate src dirs via glob, each must exist — reviewer found zero false positives — cost if wrong: future false positives need targeted exemptions

## M4 レビューで保留した指摘と判断（2026-11-27、実行台帳から移記）

M4 はタスクごとのレビューと全体の最終レビュー（修正 3be7f17 の再レビューまで）を通過した。以下は保留した Minor 指摘と、コントローラの判断の全量。台帳の行はそのまま転記したので、最終レビューの修正 3be7f17 で解消した項目（Claude の追加使用、プロトコル v2、`<synthetic>` 行、`last_answer` の区切り、プレビュー時の可用性確認、README の注記）も含む。

### 保留した Minor 指摘

- Task 1: minor (deferred): failed initial tail load clears initial_tail → later reconnect pages from seq 0 (efficiency); R / unknown-agent / decode-failure snapshot requests dropped while one is pending (set refresh_after_pending); send mode reset overwrites a mode changed during the in-flight RPC; old daemon ignores `tail` (no protocol bump) → document daemon restart; no test pinning a newline exactly at a 64 KiB boundary; initial prompt lost if start succeeds but first send_user fails
- Task 2: minor (deferred): rate_limited_detail_carries_no_account_data only in Codex test file (Claude covered by exact equality)
- Task 2: minor (deferred): no test for willRetry:true followed by terminal error/snapshot in same turn; float/missing usedPercent untested (treated as not blocked); empty reason stored as empty token
- Task 3: minor (deferred): empty/whitespace profile model/notes not rejected (CLI passes --model "" while TUI drops it); TUI model field logic overcomplicated; picker shows (none) while loading/no profiles and never shows notes; no test for safe profile + explicit auto-approve mode
- Task 4: minor (deferred): .gitattributes filter.clean/process can run during handoff git status/diff (same exposure as existing workspace git; user trusts own repo); kill_on_drop kills only direct child; recent-3 may be <3 after removing first instruction; profile load error lingers in form.error; ⇄ only from selected agent's history after TUI restart; Esc disabled while submitting (≤90 s); confirmation doesn't require reading preview to end (consider for auto-approve modes)
- Task 4: minor (deferred): every <synthetic> Claude row → Error (not only error rows); first instruction dropped silently if budget < marker (title+path near 32 KiB); invalid-model error shown twice; Codex non-fatal mid-turn Error (unsupported provider request) makes last_answer skip a completed turn; slow source-log read can block that source's own resume/finish
- Task 5: minor (deferred): README doesn't state ⇄ needs selecting an agent whose limit predates TUI start (only PROGRESS 検証記録 does); privacy paragraph could say plainly that prior instructions/output are included — read the dry-run; CLI-side evidence only in report/scratch
- final-fix 3be7f17 (Codex) re-review a019036ab379d56ee: All findings addressed, no new Critical/Important. minor (deferred): daemon stop SIGTERM fallback TOCTOU between pid read / flock probe / kill (needs PID reuse in ms; pidfd_open+pidfd_send_signal would harden); no pid != getpid() check; old daemon exiting by itself between mismatch and probe reports 'no daemon holds the instance lock'; stop test checks try_wait immediately; existing lock_free probe via InstanceLock::acquire creates/truncates daemon.lock and writes the CLI pid
- Final review: minor (deferred): Codex RateLimitSnapshot has limitId/limitName (per-model buckets) — a reached type on a bucket the agent is not using still raises RateLimited; record limitId in a debug log or accept the risk in the fixtures README
- Final review: minor (deferred): TUI handoff dialog — after a failed preview Enter does nothing (Esc and H again); let Enter or a key re-request the preview
- Final review: minor (deferred): `logs --tail 0 --follow` on an empty log replays from 0 (harmless)
- Final review: minor (deferred, M5 candidate): persist the last rate-limit state on the agent record so ⇄ survives TUI restarts without selecting the agent
- Final review: minor (deferred): some focused tests could resolve the host's claude/codex from PATH and run only `--version` (the fix wave made the CLI preview and TUI re-confirm tests use the fake Codex explicitly); keep tests independent of the host PATH

### コントローラの判断（Ruling）

- Ruling: none at pre-flight
- Task 2: Ruling: Claude limited only on status "rejected" or unknown (not allowed/allowed_warning); plan amended — reviewer cited CLI docs — cost if wrong: an unknown future "limited" status variant counts as reached (fails toward suggesting)
- Task 2: Ruling: fold Minors — reason normalized to [A-Za-z0-9_]{≤48}; Codex error with willRetry:true ignored; resets_at prefers windows at ≥100% — all three prevent wrong/unsafe suggestions — cost if wrong: none
- Task 4: Ruling: expected_prompt equality check (daemon rebuilds; mismatch → INVALID_STATE handoff_changed; TUI re-previews); daemon never uses client text — "approve exactly what is sent" — cost if wrong: an extra re-confirm when state changes
- Task 4: Ruling: last_answer skips turns with RateLimited/Error; Claude is_api_error_message rows → Error (Task 2 scope, folded) — cost if wrong: none
- Task 4: Ruling: first instruction cut at 16 KiB with marker (plan amended; full text via log path) — cost if wrong: long specs truncated in prompt (full log referenced)
- Task 4: Ruling: fold git color off, cold-log read off the global mutex (spawn_blocking), flaky restart test helper (fail fast + 10 s)
- Final review: Ruling: protocol v2; client maps both mismatch shapes to VersionMismatch with a `dgc daemon stop` hint; `daemon stop` on mismatch sends SIGTERM to the pid in daemon.lock only while another process holds the flock — a daemon left over from an older install must fail loudly and stay stoppable — cost if wrong: a stop right after a PID reuse could signal a same-UID process (ms window)
- Final review: Ruling: fold `<synthetic>` row narrowing, `last_answer` cut at the first TurnCompleted, dry-run adapter check and three README notes — each prevents a wrong suggestion or a confusing preview — cost if wrong: none

## M5 レビューで保留した指摘と判断（2026-11-27、実行台帳から移記）

M5 はタスクごとのレビュー（修正の再レビューまで）と全体の最終レビュー（修正 82bedd3）を通過した。以下は保留した Minor 指摘と、コントローラの判断の全量。台帳の行はそのまま転記したので、最終レビューの修正で解消した項目（信頼範囲の README、信頼確認の端末判定と回答のテスト、`--follow` の待ち、heartbeat 作成時の警告、停止中の次回表示、時計の巻き戻り、監査ログ、0700 と SIGKILL のテスト、README の表と見出し、PROGRESS の実 Claude 記録）も含む。

### 保留した Minor 指摘

- Task 1: minor (deferred): start-day next_after converts every matching wall minute before now (≤1439 from_local calls for * * * * * at 23:59); to_local month==0 sentinel instead of Option (brief-fixed signature) — Task 2 callers must check; child-process DST test detects pass via "1 passed" stdout text instead of --exact + exit status
- Task 2: minor (deferred): pause on paused is Ok while resume on active is INVALID_STATE("active") (asymmetric, bare messages); get/list read the store while memory is authoritative (stale after a failed persist)（2026-12-02 解消）; create_with uses stop_when_idle also to wait for start (separate flag or doc); no concurrency test tick vs run vs remove（2026-12-02 解消）; manager.rs 735 lines (split target execution if it grows); flake: provider::resolve::tests::configured_path_wins_and_version_decides_tested failed once in task-2-verify-rust-first.log, passed on rerun（2026-12-02 解消）
- Task 2: minor (deferred): schedule.list at worst-case limits ~0.85 MB (margin modest); schedule.list collapses cron whitespace while get returns stored text; a command arriving during shutdown_session after the is_empty check gets 'stopped'
- Task 3: minor (deferred): schedule rm --json prints without escape_json_line (daemon returns {}); one non-NOT_FOUND agent.get failure aborts heartbeat ls mid-output; heartbeat --json has no auto-approve marker (text only); schedule/heartbeat commands do not check kind (heartbeat rm removes either); escaping tests cover name/prompt only (not model/mode/reasons/warning mode); README storage line omits that scheduled agent title/events/queue and heartbeat target files also hold prompt text; TZ: CLI formats in its own zone with offset (optional: daemon tz in daemon.status)
- Task 4: minor (deferred): offsets renumbered after a daemon restart if a rotation had happened (Task 5 --follow treats disconnect/backwards offset as end); blocking file I/O and fork under std mutexes (runs/oldest) on runtime threads serializes script RPCs; no test for SIGKILL escalation of a TERM-ignoring group member, the 1 s drain with an out-of-group pipe holder, or 0700 of scripts/<ws>/; script tracing warnings lack workspace id/script name; script-trust/<project_id>.json not removed by project.remove; macOS unverified (pre_exec/fchdir, openat O_NOFOLLOW)
- Task 4: minor (deferred): ScriptStatus.in_file lacks #[serde(default)]; script.logs max_bytes 0-3 can return an empty page with unchanged next_offset before a multi-byte char (clamp min 4 or keep CLI default); start clamped to oldest mid-character yields leading U+FFFD (start_offset tells the client)
- Task 5: minor (deferred): --json rejection on script start/stop/trust/logs untested and README:75 JSON exception list not updated; --follow sleeps 500 ms even after a data page (catch-up ~2 min for 16 MiB; >128 KiB/s never catches up); first-call error reported as 'stopped following'; preview on stdout while answer from stdin (redirected stdout hides preview); no repeatable test for y/n/EOF terminal answers; README section heading in Japanese in an English README (brief-mandated) and Storage/Security tables omit scripts/ and script-trust/; 'Trust these 0 scripts' possible
- Task 6: minor (deferred): PROGRESS real-Claude bullet should name the wrapper flags (--safe-mode --no-session-persistence --tools '') and say the permission relay was not exercised for real; README 'the TUI requires interactive terminal output' looser than code ('the TUI has no JSON mode'); PROGRESS heartbeat bullet omits the synthetic result step; verify logs lack cargo --version; 未コミットの変更 line ignores the two unrelated untracked files
- Deferred after final review (recorded to PROGRESS): logs/start hold std mutexes across blocking I/O; no concurrency tests tick/run/remove/archive（2026-12-02 解消）; heartbeat --json lacks auto-approve marker; heartbeat ls aborts on one non-NOT_FOUND agent.get error; one missing cwd makes all of dgc.json invalid; flake configured_path_wins_and_version_decides_tested（2026-12-02 解消）; agents can trust/start scripts and create auto-approve schedules over the socket (pre-existing UID trust boundary; M6 planning)

### コントローラの判断（Ruling）

- Ruling: LocalClock: Send + Sync — shared via Arc across the scheduler loop — cost if wrong: none
- Ruling: script.list carries project_name — Task 5 trust prompt names the project — cost if wrong: one extra field
- Ruling: heartbeat target validated at schedule.create (exists, not archived → INVALID_PARAMS) — fail early instead of an immediate ended schedule — cost if wrong: none
- Ruling: process.rs extensions default to existing provider behavior — providers are the safety-critical path — cost if wrong: none
- Task 2: Ruling: a user-initiated agent.resume clears stop_when_idle (persisted) — plan intent is "dgc resume で再開できる" = the user can continue; "resume 後も同じ扱い" in the brief contradicted it (plan defect) — cost if wrong: a resumed scheduled agent keeps its provider process until archived, by user choice
- Task 2: Ruling: cap schedule name, model, mode and cron at 256 bytes (INVALID_PARAMS) — keeps list/get under 1 MiB — cost if wrong: none
- Task 2: Ruling: fold Minors 1 (do not self-stop while commands are waiting), 2 (persist next_run_at before launching → at-most-once for timed runs), 3 (ended schedules clear next_run_at), 7 (120 s boundary test, heartbeat on waiting_permission → agent_busy) — correctness and Task 3 display depend on them — cost if wrong: one extra store write per run
- Task 2: Ruling: heartbeat auto-approve visibility — Task 3 looks up the target agent and shows auto-approve in heartbeat ls/show — the agent's mode was chosen and is shown at agent creation; no protocol field needed — cost if wrong: one agent.get per heartbeat row
- Task 4: Ruling: fold Minors 1 (list shows in-memory runs absent from the current file), 2 (logs result carries start_offset so the CLI can mark skipped output), 7 (trust reports why the file could not be read instead of script_file_changed) — Task 5 builds on these RPC shapes — cost if wrong: two small result fields
- Ruling: macOS verified by the CI macos job on the PR (cannot run locally); a CI failure there is fixed before merge — cost if wrong: one more fix commit after the PR opens
- Ruling: final fix wave = README trust scope + PROGRESS decision; trust prompt requires a terminal stdout as well (preview cannot be hidden) with a testable prompt function (y/n/EOF tests); --follow skips the 500 ms wait after a full page; heartbeat create warns when the target agent is auto-approve; paused schedules show no next run; clock moving backwards recomputes next_run_at; info! audit lines (ids/names/states only) for script trust/start/stop/exit; tests for 0700 scripts/<ws>/ and SIGKILL of a TERM-ignoring group member; README archive-refusal note, storage/security tables, English heading, scheduled-agent prompt locations; PROGRESS real-Claude wrapper flags + unexercised permission relay + synthetic heartbeat step — each touches trust, approval visibility or recovery — cost if wrong: a larger fix diff to review

## M6 レビューで保留した指摘と判断（2026-11-27、実行台帳から移記）

M6 はタスクごとのレビュー（修正の再レビューまで）、受け入れで判明した Task 5 の追加、全体の最終レビュー（修正 0072eb0）を通過した。以下は保留した Minor 指摘と、コントローラの判断の全量。台帳の行はそのまま転記したので、最終レビューの修正で解消した項目（子のモード固定、モデル名の検証、ツールの panic 応答、ターン外の elicitation の Error、README の補足）も含む。

### 保留した Minor 指摘

- Task 1: minor (deferred): explicit mcp=false cannot override a profile's mcp=true (bool cannot express explicit false; Task 3 CLI/TUI note); resume does not re-check max_agent_depth after config lowered (harmless: creates refused)
- Task 1: minor (deferred): StateRootUnavailable variant untested; non-UTF-8 path var now fails every MCP create (precomputed env)
- Task 2: minor (deferred): duplicate in-flight tools/call id gets -32600 then the original result (two responses, one id); panicked tool task yields no response; no cap on concurrent calls (2 daemon connections per wait_agent)（2026-12-02 解消）; slow prep turns a full wait into daemon_timeout instead of timed_out; cancel test does not directly assert no late response; read_before reparses newer events per page (bounded by rotation)
- Task 3: minor (deferred): no test of an [mcp] orphan keeping its note at 120 cols; whole-short-form note branch covered only by the existing 120/136-col tests; README 'now ends with depth=N' changelog wording; README ls bullet omits the note for invalid links
- Task 4: minor (deferred): Claude run shows tool_call 4 vs 3 permission requests (4th unnamed); fake-check claims 'refused creates add no agents'/'parent id matches' not in saved log; daemon fixtures README lacks a link to MCP fixtures; raw Claude wire capture deleted (re-extraction kept); 'cheapest' Codex model gpt-6-luna rests on an external rate card without saved rate data
- Task 5: minor (deferred): real-run logs do not capture the actual Codex argv/effective config (inferred from harness source + build order); fail-closed path verified only synthetically; fixtures README omits mcp_launch_full_access.jsonl; user's own Codex per-tool approval config can pre-approve dgc tools (within the provider-settings invariant)
- Deferred after final review: last_answer may return an older turn's answer when the newest completed turn is unclean (README wording covers it); slow setup → daemon_timeout vs timed_out; non-UTF-8 irrelevant path var fails all MCP creates; real-run logs lack captured Codex argv; fail-closed only synthetic; macOS unverified locally (CI)
- Final re-review: minor (deferred): schedule creation checks only model length (a model starting with '-' is refused at each fire, never launched); handoff dry_run does not validate the model (the real run does); the no-op panic hook in `dgc mcp` also hides panics on non-tool threads

### コントローラの判断（Ruling）

- Ruling: McpLaunch env = DGC_STATE_ROOT/HOME/XDG_* that are set in the daemon env, nothing else — dgc mcp must reach the same daemon under Codex's restricted MCP env — cost if wrong: dgc mcp cannot connect in some setups
- Ruling: dgc mcp uses the CLI's path resolution and Client::connect (no autostart) — avoids a second daemon — cost if wrong: none
- Ruling: schedule and handoff agents keep mcp=false, depth=0, parent_id=None — M6 scope is explicit sub-agents — cost if wrong: none
- Task 1: Ruling: fold Minors — dedicated error message for mcp_environment_not_utf8 / mcp_executable_unavailable; README/AGENTS note that the MCP server name `dgc` is reserved; restore explicit provider/mode handoff coverage — cheap clarity and lost coverage — cost if wrong: none
- Task 2: Ruling: fold Minors 1 (last_answer pages backwards, bounded, when the tail starts mid-turn), 2 (descendant check before subscribing), 3 (oversized/unterminated line → -32700, keep serving), 4 (unknown tool / malformed call → -32602), 5 (list_descendants from agent.list parent_ids), 6 (wait budget margin vs Codex tool_timeout_sec), 7 (reuse default_title), 8 (tests: nonexistent id, timeout clamp, server/discover → -32601), 9 (PROGRESS: dual-era fallback note) — robustness of the agent-facing API and its recovery — cost if wrong: a larger fix diff
- Task 2: Ruling: MCP versions stay 2025-11-25 and 2025-06-18 (2025-03-26 requires batches, which are rejected); acceptance records each real client's first method, requested/accepted version, fallback, tools/list + tools/call, and cancellation — cost if wrong: a real client cannot connect, found in Task 4
- Task 3: Ruling: fold Minors 1 (agent_tree unit test for corrupted records: self-parent, forged-depth cycle, cross-workspace parent, depth u32::MAX), 2 (README: the parent note also appears for records whose parent link is invalid) , 3 (README/commit note: `ls` rows now end with depth=N) — pin the safety-by-construction and document visible output change — cost if wrong: none
- Ruling: plan defect — add Task 5 (relay Codex MCP elicitations as permission requests; form elicitations declined with an Error event) and re-run the Codex real check there — the spec's acceptance requires sub-agents from Codex too, and approvals must stay with the user — cost if wrong: one more adapter task
- Ruling: every mcp=true Codex launch adds -c mcp_servers.dgc.required=true (fail closed: thread start fails if dgc mcp cannot start; fixes the startup race); non-auto-approve Codex launches also add default_tools_approval_mode="prompt" (every dgc tool call asks the user regardless of annotation heuristics); auto-approve launches keep Codex's default for dgc tools (approval_policy=never would deny prompted tools) — both per-launch -c only inside the MCP gate, never in a shared CODEX_HOME — real Codex check re-run with production args only — cost if wrong: an MCP startup failure now fails the Codex agent instead of running without tools
- Task 5: Ruling: fold Minors 1 (AllowForSession → single accept, no _meta.persist, unit test), 2 (form-decline coverage: non-empty required, other codex_approval_kind, blank/missing tool_name, non-object schema type), 3 (assert escaped display or rename the test), 4 (turn-2 running + late explicit turn-1 request → cancel), 5 (fixtures README: tool_name/params come from _meta; serverName is Codex-set), 6 (module doc: shutdown cancels elicitations) — cost if wrong: none
- Ruling: final fix wave = pin Claude children (parent_id set, no mode) to `manual` like schedules + argv test; fold Minors 1 (PROGRESS Task 1 line points to later rulings), 2 (README: --json strings escape DEL/C1/bidi as \u), 3 (README: profile mcp=true is ignored by handoff and schedules), 4 (Error event when an elicitation is cancelled outside a turn), 6 (daemon validates model: no leading '-', ≤256 bytes), 7 (README: tool error body {kind, code?}), and should-fix T2 panic → -32603 — approval guardrail plus cheap clarity/robustness — cost if wrong: a slightly larger fix diff
