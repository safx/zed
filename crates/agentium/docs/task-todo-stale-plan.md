# To do の Stale グループの実装プラン

Rev 1 (2026-11-23)

改訂履歴:

- Rev 1: 初版。2026-11-23 の「To do が多くなりすぎる」議論と、`todo.json` の実データの集計を反映。

## 1. 目的とスコープ

サイドバーの To do 件数ピルが、人が今やることを表さなくなっている。2026-11-23 14:42 UTC 時点の
`~/Library/Application Support/Agentium/todo.json` では、Off task を除く open item 34 件がピルに
数えられている (未回答の質問は別に加算される)。そのうち提案 (Pick) は 17 件で、13 件は 3 日以上
更新がない。

原因は次の 2 つが重なっていること。

- エージェントが自分で `add` した item は Requested になる (`inbox_todo_view.rs:717-725`)。ところが
  エージェントはそのままターンを終えるので、再開のきっかけがない。
- 担当を外す操作は手動しかない (`agentium.rs:4397`、`5026`)。

一定期間動いていない提案を Stale グループに畳み、件数から外す。item は閉じない。

3 日以上更新のない提案 13 件の内訳は、Requested 10 件、Assigned 2 件、Open 1 件。人の Go を
待ったまま 3 日動いていない Open / Assigned の提案も、意図して Stale に含める。3 日選ばれなかった
提案は、すぐには選ばれない。Stale からも Go を送れる。

得たいもの:

- サイドバーのピルと Inbox の To do レーンが、直近に動いた item だけを数える。
- Stale の item はいつでも開いて Go / Skip / Done でき、右クリックで Pick に戻せる。
- エージェントとコーディネーターの `todo list` に Stale が見える。

やらないこと (§7 に回す):

- 条件付きの待機 (`--after-merge #PR`、`--after <日付>`)
- ピルを「人待ち」だけの件数に分けること
- Stale の自動クローズ
- セッション終了をきっかけにした Stale 化

決定 (2026-11-23 にユーザーが確認済み):

1. 対象は提案 (Pick) だけで、You do は Stale にしない。対案は両方とも対象にする案。
2. 閾値は `updated_at` から 3 日。対案は 5 日。
3. きっかけは時間だけ。2026-11-23 の議論では「持ち主のセッション終了、または N 日更新なし」と
   話したが、セッション終了は使わない (理由は §3.1)。

想定する効果: 上記の `todo.json` に、`open && !aside && kind が対象 && now - updated_at >= 閾値`
を Stale とする規則を各案で当てた結果。ピルの To do 分だけで、質問は含まない。

| 案 | 対象 | 閾値 | 全 task | Mastra update | Review |
|---|---|---|---|---|---|
| P3 (推奨) | 提案 | 3 日 | 34 → 21 | 8 → 3 | 8 → 5 |
| P5 | 提案 | 5 日 | 34 → 30 | 8 → 7 | 8 → 6 |
| B3 | 提案と You do | 3 日 | 34 → 4 | 8 → 0 | 8 → 0 |
| B5 | 提案と You do | 5 日 | 34 → 22 | 8 → 5 | 8 → 2 |

P3 の 21 件は You do 17 件と、3 日以内に動いた提案 4 件からなる。P3 で、ピルは
「You do の件数 + 直近 3 日に動いた提案」に落ち着く。表の値は 2026-11-23 時点のもので、
放置された提案は 3 日以内にすべて閾値を越えるため、P5 などの数字はすぐに変わる。残る You do
(待ち、判断、sandbox で回ってきた作業) は Stale では減らない。これは §7 の次段で扱う。

閉じた提案 61 件のうち、最後の依頼 (`max(created_at, request.at)`) から閉じるまでに 3 日以上
かかったものは 2 件、5 日以上は 1 件だった。途中の更新を数えていないので、これは上限の値になる。
こうした item は閉じる前に一度 Stale を通るが、Stale からもそのまま閉じられる。

## 2. 確認済みの前提

- `TodoItem` は `updated_at`、`rank`、`aside` を持つ (`inbox_todo_view.rs:109-138`)。保存先は
  `todo.json`。
- `updated_at` を書き換える経路は次のとおり。
  - `add` (`:744`)
  - `assign` (`:809`)
  - `take` (`:836`)
  - `set_arena` (`:860`)
  - `unassign` (`:883`)
  - `withdraw` (`:907`)
  - `done` (`:990`)
  - `update` (`:1023`)
  - Go の送信 (`:1225`)

  `sort` (`:755-777`) と `set_aside` (`:779-791`) は書き換えない。`sort` は `aside` を自分で
  書き換える。`set_aside` を呼ぶのは右クリックメニュー (`agentium.rs:6670`) とテスト (`:2477`)
  だけ。
- 表示順は `todo_display_key` (`:1965-1968`) が決める。グループは 0 = Pick、1 = You do、
  2 = Off task。使っているのはビューの `open_items` (`:1452-1463`)、`todo list`
  (`agentium.rs:4535`)、テスト (`inbox_todo_view.rs:2456`) の 3 か所。
- `open_items` を呼ぶのは次の箇所。どれも列挙に使うだけで、件数は数えない。
  - 描画 (`:2084`)
  - 本文のキャッシュ (`:1532`)
  - `chosen_ids` (`:1579`)
  - 担当者の行 (`agentium.rs:10048`)
  - テスト (`:3077`)

  `task_overview.rs` はビューを持つだけで、item を読まない。
- Off task の描画は `:2107-2131` と `:2199-2225`。畳む状態は `show_aside` に持つ。Off task の
  item に選択があるときは、グループを開いてトグルを無効にする (`aside_chosen`、`:2113-2117`)。
- 件数を数えている箇所は 3 つ。
  - サイドバーのピル: `pending_todo_count` (`agentium.rs:11509-11530`)。aside を除く。
  - Inbox の To do レーンの行: `agentium.rs:10776`。aside を除く。
  - Completed 行の「To do N」チップ: `agentium.rs:10765-10770`。aside も含め、そのセッションが
    担当する open item を数える。
- `TodoListEntry` (`agentium.rs:519-535`) は `aside` を `#[serde(default)]` で持つ。CLI は
  `main.rs:1087-1091` で `{state}, off task` と出力する。
- `todo sort` は open item をすべて 1 回ずつ並べないと失敗する (`check_sort`、
  `inbox_todo_view.rs:1972`)。
- 件数の上限 30 は aside を含む open item をすべて数える (`:690-699`、`:709-713`)。
- Working / Interrupted の元になる `holders` と `interrupted` はメモリ上にしかなく、永続化されない
  (a8c24f43aa、`session_stopped` `:926-941`)。
- item の右クリックメニューは `deploy_todo_item_menu` (`agentium.rs:6629-6687`)。
  Withdraw Request と、Move to Off Task / Back to Task を出す。イベントは `ItemMenu { todo_id,
  aside, position }` (`agentium.rs:5010-5016`)。
- `HUB_INSTRUCTIONS` (`task_coordinator.rs:39`) は、ハブにバッチのたびに `todo sort` させ、
  off task の item は `--aside` 側に残させている。
- agentium crate には `.cached(` のビューがない。`AgentiumApp` は 2 秒ごとに notify する
  (`_busy_badge_refresh_task`)。

## 3. 設計

### 3.1 判定

```rust
pub const STALE_AFTER: chrono::TimeDelta = chrono::TimeDelta::days(3);

impl TodoItem {
    pub fn is_stale(&self, now: DateTime<Utc>) -> bool {
        self.is_open()
            && !self.aside
            && self.kind == InboxTodoKind::Proposal
            && now - self.updated_at >= STALE_AFTER
    }

    /// The sidebar pill and the Inbox To do lane count these.
    pub fn counts_as_pending(&self, now: DateTime<Utc>) -> bool {
        self.is_open() && !self.aside && !self.is_stale(now)
    }
}
```

- Stale は `updated_at` から導出し、保存しない。スキーマも移行も変えない。
  - 保存しない理由: フラグとして保存すると、立てるためのタイマーと、§2 の全経路で下ろす処理が
    要る。導出にすれば、既存の経路がそのまま Stale を解く。
- `now` は呼び出し側が描画やリクエストごとに 1 回 `Utc::now()` で取って渡す。判定の中では
  時刻を読まない。テストは固定の `now` を渡す。
- aside が優先する。Off task の item は Stale にならない。すでに畳まれて件数からも外れており、
  人かコーディネーターが意図して置いたものなので。
- Working の item は特別扱いしない。
  - 理由: Go は `updated_at` を書き換えるので、Working のまま Stale になるのはターンが 3 日以上
    続いた場合だけ。そのためだけに `holders` を判定に渡すことはしない。
- 対象を提案だけにする理由 (決定 1):
  - You do は人が持つ約束。SKILL.md:55 は「あとでやる」と言ったことを失わないために You do に
    入れさせている。3 日で畳むとその目的に反する。
  - B3 案では、ピルに残るのが 34 件中 4 件になる。#984 (PR #953 のマージ前に environment を作る)
    のような期限付きの item も隠れてしまう。
- セッション終了をきっかけにしない理由 (決定 3):
  1. `holders` と `interrupted` は永続化されないので、再起動後にはセッションが終わったか判定
     できない。
  2. `claude --resume` は同じ session_id で続く。閉じた担当タブは復元できる設計でもある
     (Inbox 仕様 #3b)。セッションが終わっても、放棄されたとは限らない。
  3. open item の担当 30 件のうち 15 件は Claude のプロセスが生きたまま数日放置されている。
     時間ならこれを拾えるが、セッション終了では拾えない。

### 3.2 Stale を解く操作

- §2 の既存の経路はすべて Stale を解く (`updated_at` を書き換えるため)。Go を送る、担当を
  付け外す、`todo take`、`todo update` など。`done` は item を閉じる。
- 新しく `InboxTodos::keep(todo_id)` を足す。`updated_at` だけを書き換えて persist と notify を
  する。open でない item にはエラーを返す。右クリックの「Back to Pick」から呼ぶ。
- `set_aside` は `updated_at` を書き換えるように変える。呼ぶのは人の右クリック (Move to Off Task /
  Back to Task) だけなので、人の操作として Stale を解く。変えないと、3 日以上前に Off task に
  入れた item を Back to Task で戻したとき、そのまま畳まれた Stale に落ちてしまう。
- `sort` は Stale を解かない。`--aside` から外れて戻った item も同じ。ハブはバッチのたびに sort
  するので、sort で解けるとコーディネーターのいる task では Stale が永久に発生しない。これは
  回帰テストで固定する (§5)。

### 3.3 表示

- `todo_display_key(item, now)` に変え、グループを 0 = Pick、1 = You do、2 = Stale、3 = Off task に
  する。§2 の呼び出し元 3 か所に `now` を渡す。各グループの中は今までどおり rank 順、その後に id 順。
  `open_items` も `open_items(now, cx)` に変え、§2 の呼び出し元から `now` を渡す。
- ビューの Stale グループは You do と Off task の間に置く。
  - 既定で畳む。トグルは `▸ Stale · N`、ヒントは「No update for 3 days」。
  - 畳む状態は `show_stale` に持つ。`show_aside` と同じく永続化しない。
  - Stale の item に選択 (Go / Skip / Done) があるときは、Off task と同じくグループを開いて
    トグルを無効にする (`aside_chosen` の前例)。
- Stale の item 自体の描画は変えない。Go を送ると `updated_at` が変わるので、送った時点で Pick に
  戻る。
- 右クリックメニュー:
  - `ItemMenu` イベントに `stale: bool` を足す。
  - Stale の item には「Back to Pick」(`keep`) を足す。
  - 既存の Withdraw Request と Move to Off Task はそのまま残す。
- `open_items` の doc コメント「newest first within each」(`:1450-1451`) はコードと合っていない
  (実際は rank 順、その後に id の昇順)。このステップで直す。

### 3.4 件数

- `counts_as_pending(now)` を `agentium.rs:11520` (ピル) と `agentium.rs:10776` (Inbox の
  To do レーンの行) で使う。
- Completed 行のチップ (`agentium.rs:10765-10770`) は変えない。
  - 理由: このチップは「人が今やること」ではなく、そのセッションが item を持っていることを示す。
    今も Off task を含めて数えているので、Stale だけ外すと Off task と扱いがずれる。
- 上限 30 (`inbox_todo_view.rs:690-713`) は変えない。Stale も Off task も数える。
  - 理由: 上限はエージェントが追加しすぎるのを止める歯止め。隠れた item を外すと、上限なく
    増えられてしまう。
  - 代わりにエラー文で、Stale と Off task に何件あるかを示す。人がどこを閉じればよいか分かる
    ように。

### 3.5 CLI とエージェント向けの文書

- `TodoListEntry` に `#[serde(default)] pub stale: bool` を足す。
- `main.rs:1087`: Stale なら `{state}, stale` と出力する。aside が優先し、その場合は
  `off task` と出す。
- `todo list` の順は新しい表示順に従う。Stale は You do の後に並ぶ。
- `check_sort` は変えない。Stale の item も open なので、sort では名前を挙げる必要がある。
  rank は Stale グループの中の順になる。並べても Stale は解けない (§3.2)。
- `HUB_INSTRUCTIONS` に次の内容を 1 文で足す。
  - `stale` と出た item は 3 日間更新がないもので、`todo sort` では引き続き名前を挙げる。
  - Stale の item と同じ内容を新しく add しない。
  - Stale だという理由だけで `--aside` に動かさない。
  - 理由: Off task は「task の完了に不要」という別の意味。同じ枠に混ぜない。
- SKILL.md:56 (`todo list` の説明) に次の内容を 1 文で足す。
  - `stale` は 3 日間更新のない提案を表す。
  - 自分の Stale の item が終わっていれば `todo done` で閉じる。
  - 再び扱うときは `todo update` で内容を直す。延命のためだけの `update` はしない。
  - SKILL.md は稼働中のエージェントに即時反映される (repo への symlink)。古いバイナリでは
    `stale` が出ないだけなので害はない。
- README:361 (Task Overview の To do の段落) に、Stale グループ、件数から外れること、
  Back to Pick を書く。

## 4. 実装ステップ

1 PR、1 段で入れる。コミットは次の順に積み、レビューは積んだ diff で分けてよい。

1. モデル: `STALE_AFTER`、`is_stale`、`counts_as_pending`、`keep`、`todo_display_key(item, now)`
   を足し、`set_aside` が `updated_at` を書き換えるようにする。単体テストを書く。
2. ビュー: Stale グループ、`show_stale`、選択があるときに開く処理、`ItemMenu.stale`、
   Back to Pick。あわせて `open_items` のコメントを直す。
3. `AgentiumApp`: ピルとレーンの件数を変え、上限のエラー文を直す。
4. CLI: `TodoListEntry.stale` と `todo list` の出力。
5. 文書: README、SKILL.md、`HUB_INSTRUCTIONS`。

## 5. テスト計画

`inbox_todo_view.rs` の tests モジュールに書く。import は個別に行い、`use super::*` は使わない
(gpui の `test` マクロとの衝突を避けるため)。

- `is_stale` の境界:
  - `STALE_AFTER` の 1 秒前は false、ちょうどなら true。
  - aside の item、You do、Done の item は常に false。
- Stale を解く操作: `updated_at` を 4 日前にした item に、`keep`、`update`、`assign`、`take`、
  `withdraw` のそれぞれを当てると Stale でなくなる。
- `set_aside`: 4 日前に Off task に入れた item を `set_aside(false)` で戻すと Pick に出る
  (Stale にならない)。
- 回帰: `sort` を当てても Stale のまま。4 日前の Off task の item を、sort で `--aside` から
  外して戻した場合は Stale になる (ハブがバッチのたびに sort するため)。
- 表示順: Pick、You do、Stale、Off task の順。Stale の中は rank 順、その後に id 順。
- `counts_as_pending` は Stale と aside の item を除く。
- ビュー (`cx.add_window_view`):
  - Stale グループは既定で畳まれ、件数が出る。
  - Stale の item に選択を付けるとグループが開く。
  - 時刻は item の `updated_at` を過去にずらして作る。タイマーは使わない。
- `TodoListEntry` を `stale` なしの JSON から読むと false になる。

検証:

- `cargo test -p agentium`
- `./script/clippy`: 先に `df -h` で空きを確かめる (`--release` の別ビルドで容量が足りなくなった
  ことがある)。
- `cargo fmt -p agentium` は実行しない (crate が rustfmt 未適用で、無関係な行が大量に動く)。
- 実機: 上記の `todo.json` のまま起動し、次を確かめる。
  - サイドバーの各 task の件数が、検証する時点で §1 の規則から計算し直した値と一致する。§1 の
    表の値は 2026-11-23 時点のものなので、そのまま使わない。質問の件数は別に足される。
  - Task Overview で Stale が畳まれている。
  - Back to Pick で Pick に戻り、ピルが 1 増える。

## 6. リスクと未決事項

- 閾値をまたいだ item の移動: 判定は描画のたびに行う。`.cached(` がなく 2 秒ごとに notify が
  あるので、開いたままの Overview でも 2 秒以内に動く見込みだが、まだ検証していない。実機で、
  `updated_at` が閾値の直前の item を置いて確かめる。
- Stale の item は閉じないと残り続け、上限 30 に数えられる。今いちばん多い task は aside を
  含めて 9 件で、まだ余裕がある。上限に近づくようなら §7 の自動クローズを前倒しする。
- Go が 3 日以上前の Interrupted の item は、Interrupted の表示のまま Stale に入る。続きを
  送るか取り下げるかを人が決める item なので、これで許容する。
- `keep` は `updated_at` を書き換えるので、Inbox のレーンの行の時刻 (`agentium.rs:11081`) も
  新しくなる。手で戻したことも更新とみなす。
- 閾値は定数とし、設定項目にはしない。

## 7. 次段 (今回は作らない)

- 条件付きの待機: `todo add --after-merge #PR` / `--after <日付>` で、条件を満たすまで隠す。
  2026-11-23 の分類では 6 件が該当。
- ピルを「人待ち」(You do と、Go 待ちの Pick) だけの件数に分ける。
- You do として登録された判断事項を `todo ask --assume` に寄せる (SKILL.md の書き換え)。
  5 件が該当。
- push、PR、課題コメントのように sandbox のせいで人に回ってくる作業を、権限設定で
  エージェントに戻す。5 件が該当。
- Stale の自動クローズ (たとえば 30 日で Skipped にし、理由をメモに残す)。
- セッション終了をきっかけにした Stale 化。永続化したマーカーが前提になる。
