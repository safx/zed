# Agentium で公式 Codex TUI を使うための Phase 0 調査

2026-12-16 時点。macOS arm64、Codex CLI 0.177.4、Agentium `b3f4cddff4`、T3 Code `726bc9621b` で確認した。

**公式 TUI を維持したまま、起動、履歴の復元、利用枠の更新、メッセージ送信を App Server と連携できる。** 会話の追跡と Codex のサンドボックスから Agentium CLI への接続は、隔離した環境で検証した。

## 追加検証後に決めた仕様

- **新規会話の権限（Q1 A）**　利用者が Agentium に指定した既存の Codex 権限プロファイルを、管理タブの新規起動と `/new` に自動適用する。未指定なら Codex の設定に従う。復元時は保存済みの権限を尊重し、Codex の設定ファイルは書き換えない。
- **復元時のキュー（Q2 B）**　Todo からの復元やタブ選択時は、確認を挟まず Codex 標準の動作に任せる。既に送信済みの入力が自動で実行される場合がある。Agentium は既存キューを再投入・削除しない。新しい Todo の送信には引き続き Go 操作が必要。

## 推奨構成

```text
Agentium の Codex タブ
  ├─ PTY ─ 公式 codex --remote ─ タブ専用の中継ソケット ─┐
  └─ Agentium の制御用クライアント ──────────────────────┴─ codex app-server
                                                            └─ ツール実行 → agentium CLI
```

- 起動中のタブごとに App Server を1個持ち、同じ Codex バイナリとアカウント環境で TUI を起動する。ソケットは利用者専用のディレクトリに置く。閉じたら子プロセスを回収し、復元待ちのタブには起動しない。
- Todo・質問・Plan の参照先はプロバイダーと永続的な `thread.id` で管理する。タブ名、PID、作業ディレクトリは識別子に使わない。実行中はタブと現在の会話の対応を別に持つ。
- 中継では公式 TUI のリクエストと応答、状態通知を読み、指定がある場合は新規会話の作成時に権限プロファイルを渡す。承認には TUI だけが応答する。制御用クライアントは通常 `thread/resume` せず、残量取得や送信を担当する。本番では会話本文や認証情報をログに残さない。
- 切り替え中、切断中、読み取り専用、送信先が曖昧な状態では外部送信を止める。再接続時は古い接続の応答を捨てる。中継の互換性が崩れても TUI の操作を維持する。

## T3 Code から採用できる点

手元の `~/src/tmp/t3code` で、次の実装を確認した。

| 実装 | Agentium への適用 |
| --- | --- |
| [CodexAdapter の ID 管理](https://github.com/pingdotgg/t3code/blob/726bc9621b6fc6b19998e563a7019c467cd5b9c6/apps/server/src/orchestration-v2/Adapters/CodexAdapter.ts#L1173-L1215) | アプリ内の ID と Codex の `thread.id` を分け、復元には保存したネイティブ ID を使う。 |
| [子プロセス起動](https://github.com/pingdotgg/t3code/blob/726bc9621b6fc6b19998e563a7019c467cd5b9c6/apps/server/src/orchestration-v2/Adapters/CodexAdapter.ts#L2250-L2305) と [起動引数](https://github.com/pingdotgg/t3code/blob/726bc9621b6fc6b19998e563a7019c467cd5b9c6/apps/server/src/provider/codexLaunchArgs.ts#L19-L28) | T3 Code は標準入出力で App Server を制御し、対応版で `thread_unload_delay_secs=0` を設定する。公式 TUI も接続する Agentium では Unix ソケット上の WebSocket を使える。 |
| [起動時の利用枠取得](https://github.com/pingdotgg/t3code/blob/726bc9621b6fc6b19998e563a7019c467cd5b9c6/apps/server/src/provider/CodexProvider.ts#L710-L730) と [更新通知](https://github.com/pingdotgg/t3code/blob/726bc9621b6fc6b19998e563a7019c467cd5b9c6/apps/server/src/orchestration-v2/Adapters/CodexAdapter.ts#L5970-L5988) | 初回の取得と実行時の更新を組み合わせる。 |
| [復元](https://github.com/pingdotgg/t3code/blob/726bc9621b6fc6b19998e563a7019c467cd5b9c6/apps/server/src/orchestration-v2/Adapters/CodexAdapter.ts#L9693-L9728) と [Steer](https://github.com/pingdotgg/t3code/blob/726bc9621b6fc6b19998e563a7019c467cd5b9c6/apps/server/src/orchestration-v2/Adapters/CodexAdapter.ts#L9986-L10008) | 復元には既知の ID、実行中の指示追加には対象ターンの ID を明示する。 |

T3 Code は自身の UI が会話を選択する。Agentium では公式 TUI が独立して切り替えるため、その結果を知る経路が追加で必要になる。

## どの会話が開いているか

| 操作 | TUI 側の通信 | 初期化しただけの別クライアントから見えたこと |
| --- | --- | --- |
| 起動・`/new` | `thread/start` の成功応答に新しい ID | `thread/started` が届いた。タイトル生成用の一時スレッドも混ざった。 |
| `/resume <id>`・一覧からの復帰 | `thread/resume` の成功応答に選択した ID | 読み込み済みの会話への復帰時、`thread/started` は届かず、表示先を示す専用通知もなかった。 |
| `/fork` | `thread/fork` の成功応答に分岐先の ID | 即時アンロード設定でも、親と分岐先の両方が `thread/loaded/list` に残った。 |
| ターン開始と終了 | `turn/started`、`turn/completed`、項目、利用枠の通知 | `thread/status/changed` は届いた。ターンや利用枠の詳細は別クライアントも `thread/resume` すると届いた。 |
| 承認待ち | `item/commandExecution/requestApproval` | 未購読でも `activeFlags` に `waitingOnApproval` が出た。購読すると承認要求も両方に届いた。TUI で取り消すと解決通知が届いた。 |

TUI の接続ごとに JSON-RPC の要求 ID と成功応答を対応付け、`result.thread.id` を採用する。今回の通常会話は `threadSource=user`、タイトル生成は `threadSource=thread_title` かつ `ephemeral=true` だった。`thread/read` によるプレビューや補助スレッドで表示先を変更しない。失敗した復元で担当を書き換えない。

記録した通信で、起動 A → 新規 B → 一覧から A に復帰 → 分岐 C を再検証した。標準設定と即時アンロード設定の2回で、追跡した ID は次の通常入力の宛先と計7回すべて一致した。実行中に試した `/new` は TUI が拒否し、切り替えリクエストも出なかった。サブエージェントの表示切り替えや全バージョンでの一致は未検証。

## 復元と検索

- 1往復した後に TUI と App Server を終了し、同じ `CODEX_HOME` で起動し直した。`thread/list` から ID を取得して `codex --remote unix://… resume <id>` を起動すると、前回の入出力が表示された。続けて送った入力が前回の履歴と一緒にモデルに渡った。
- 初回送信前の空会話は再起動後の一覧に現れず、復元は `no rollout found` で失敗した。空会話の ID は仮扱いにし、閉じた際に未割り当てへ戻す。保存済みの会話で一時的な復元エラーが起きた場合は紐付けを残す。
- 別の App Server が同じ会話を開いていると、履歴は表示できても `already has an active writer` で読み取り専用になった。先に開いた側を終了し、TUI の再試行で書き込みを復旧できた。Agentium 内なら既存タブを優先し、外部で開いていれば理由を表示する。復元後の送信は成功応答まで待つ。

### 本文検索

`thread/list.searchTerm` の対象はタイトル。再起動直後に [実験的な検索 API](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/app-server-protocol/src/protocol/common.rs#L861-L904) を使うと、会話を読み込まずにユーザーの日本語入力とアシスタントの回答を検索できた。`thread/search` は該当会話と抜粋、`thread/searchOccurrences` は会話内の一致箇所を返す。後者は `limit=1` とカーソルで2件目まで取得できた。検索の前後とも `thread/loaded/list` は空だった。

大文字小文字の違う入力が両方ヒットし、`Zebra.*Tail` は `ZebraInputTail` に一致しなかった。[Claude の grep](README.md#agentium-claude-grep) と同じ正規表現、`-i`、`-c` を提供する場合は、リポジトリの worktree に対象を絞り、`thread/turns/list` や `thread/read(includeTurns=true)` で得たユーザー・アシスタント本文に Rust の正規表現を適用する。再起動後、復元前でも両方から本文を取得できた。全履歴の検索性能は未測定。

## メッセージ送信

| 操作 | 検証結果と提案 |
| --- | --- |
| 下書き | PTY の bracketed paste で複数行を挿入。手動で Enter を押すまでターンは開始されなかった。入力欄の状態を確認できないときは自動入力を避ける。 |
| `--submit` | `thread/queue/add` は未購読でも成功した。待機中は即時、実行中は完了後の次ターンで処理され、公式 TUI に本文が表示された。`codex queue --remote … --thread … --message …` でも実行中のキュー投入に成功した。 |
| `--steer` | `turn/steer` に `expectedTurnId` を渡すと同じターンに追加入力が届いた。古い ID は拒否され、入力も届かなかった。 |
| 承認待ち | Agentium からの送信を拒否する。承認・拒否の操作は TUI に任せる。 |

実行中に `turn/start` を重ねると同じターンに追加入力された。通常の送信でキューが使えない場合にこれで代替すると、意図せず作業に割り込む。[キューの操作](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/app-server-protocol/src/protocol/common.rs#L638-L682) は 0.177.4 では実験的 API。

### 切り替え・再送・復元時のキュー

| 再現手順 | 実測した挙動 | Agentium 側の対策案 |
| --- | --- | --- |
| 会話 A から B へ `/new` で移動後、A の ID に送信 | 標準設定では A が裏で実行され、B の画面には表示されなかった。即時アンロード設定では A のキューに残り、A を再開したときに実行された。 | タブを指定した送信と TUI の会話切り替えを直列化する。送信直前に接続と会話 ID を照合し、切り替わっていれば送信を中止する。 |
| 同じ `clientUserMessageId` と本文を実行中に2回、完了後にもう1回送信 | 異なるキュー ID が3個発行され、3ターン実行された。 | タイムアウトなどで受理されたか不明な場合は自動再送しない。 |
| 承認待ちの会話に送信 | `waitingOnApproval` 中でも受理された。Esc で取り消した後もキューに残った。 | 承認待ちを Agentium 側で確認し、キューに投入しない。状態確認と投入の間に起きる競合には注意する。 |
| 実行中に次の1件を投入し、TUI とサーバーを停止して再起動 | `thread/queue/list` と `thread/read` での事前確認では実行されず、TUI の復元直後に1件が実行された。先に Esc でターンを中断したケースでは復元後4秒経ってもキューに残った。 | 追加確認を挟まず復元する。保留中の入力を Agentium から強制実行しない。 |

終了の検証はテスト用プロセスに対して実施した。実際の Agentium の Cmd+W やアプリ終了操作では未検証。キューの件数だけから自動実行の有無は判断できない。

## CLI の識別と権限

モデルの `exec_command` と TUI の `!` は、ともにタブ専用 App Server の子プロセスになった。隔離した HOME で実際の `target/debug/agentium tab self --json` と `agentium todo take` をテスト用ソケットに向け、両方の接続でカーネル由来の祖先 PID に App Server が含まれ、TUI は含まれないことを確認した。実際の Todo は変更していない。

- [タブの PID 照合](src/agentium.rs#L3828) に生存中のタブ専用 App Server を追加する。プロセス終了時に登録を外す。PID が識別するのはタブまでで、旧会話のバックグラウンド処理やサブエージェントの帰属が曖昧なら更新を拒否する。
- [CLI 受信側の祖先取得](src/main.rs#L2368-L2440) を利用する。現状の [tab self](src/main.rs#L2641) は呼び出し側の申告値、[todo take](src/main.rs#L2748) は受信側の祖先を使う。検証時はサンドボックス内の `ps` も拒否された。送信者の確認には受信側を使い、環境変数の `CODEX_THREAD_ID` は補助情報に留める。
- macOS の `workspace-write` でモデルが実行したコマンドは、テスト用 Unix ソケットへの接続が `EPERM` になった。TUI の `!` からは接続できた。
- 一時環境で `:workspace` を継承した名前付き権限プロファイルを用意し、ネットワークプロキシを有効化して `network.unix_sockets` にテスト用パスだけを登録した。TUI が起動時に `sandbox=workspace-write` を指定したため、既定プロファイルの設定だけでは反映されなかった。実験的な `thread/settings/update` で明示的に選択すると CLI が接続でき、対照用の別ソケットは引き続き拒否された。

公式 TUI の `/permissions` から同じプロファイルを手動選択しても `thread/settings/update` が送られ、実際の CLI が接続できた。プロファイルを選んだ会話では `/resume`、サーバー再起動後の復元、`/fork` のいずれでも CLI の接続に成功した。一方、自動適用なしの `/new` は標準の `workspace-write` に戻り、同じ CLI が `EPERM` になった。

### 新規会話に権限を適用するタイミング

1. 対象の `cwd` で `permissionProfile/list` を呼び、指定された ID があり `allowed=true` であることを確認する。プロファイルはファイルやネットワークの権限全体に影響する。
2. 新規の通常会話を作成する `thread/start` に限り、中継で `sandbox` を外して `permissions` に選択済み ID を渡す。[この2フィールドは併用できず、後者は実験的 API](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/app-server-protocol/src/protocol/v2/thread.rs#L99-L106)。復元、分岐、補助スレッド、TUI での権限変更には介入しない。
3. 成功応答の `activePermissionProfile.id` を確認する。未定義の ID を指定した試験では `thread/start` がエラー `-32600` を返し、モデル呼び出しは0件だった。指定を適用できない場合は理由を表示し、別の権限で自動再試行しない。

検証用の中継で、起動引数として渡した最初の入力と `/new` 直後の最初の入力から、それぞれ `agentium tab self --json` が成功した。作成後の `thread/settings/update` は0件で、タイトル生成は `:read-only` のままだった。

別の試験では、読み取り専用のプロファイルで会話を作り、入力を1件キューに残して終了した。新規用の指定を CLI 接続可能なプロファイルに変えてから復元しても、保存済みの読み取り専用プロファイルが維持され、キューの1件は Codex が1回だけ処理した。その後の `/new` では新しい指定が適用され、CLI が接続できた。組織の管理ポリシーがある環境は未検証。

## 利用枠

初回は `account/rateLimits/read`、以降は TUI に届く `account/rateLimits/updated` を使う。模擬応答で 300 分枠の使用率 23%、10,080 分枠の使用率 61% とリセット時刻を取得できた。残りはそれぞれ 77%、39%。枠の長さを確認して表示し、未取得は不明として扱う。追加購入クレジットは対象外。未認証での初回取得は認証エラーになった。実アカウントでの初回値、複数の利用枠、アカウント切り替えは未検証。

## 検証条件と次の確認

公式 CLI の PTY、Unix ソケットの中継、独立した JSON-RPC クライアントを使い、Responses API をループバック上で模擬した。`HOME` と `CODEX_HOME` は一時ディレクトリ。ユーザーの認証情報や既存セッションは使っていない。通常版と実験版のスキーマは `codex app-server generate-json-schema --out <dir>` と同コマンドの `--experimental` 付きで比較した。

次は Agentium の実タブで、切断・復元失敗時に誤送信しないこと、CLI ソケットの権限設定、タブを閉じた際のプロセス回収を先に確認する。実アカウントの利用枠と GPUI の表示は別途結合テストが必要。

通信仕様は [Codex App Server](https://learn.chatgpt.com/docs/app-server)、権限の組み合わせは [Codex の権限プロファイル](https://learn.chatgpt.com/docs/permissions) と [macOS 向けの実装](https://github.com/openai/codex/blob/rust-v0.177.4/codex-rs/sandboxing/src/seatbelt.rs#L145-L169) を参照。
