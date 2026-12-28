# edgar_growth — 開発ループのルール

SEC EDGAR の companyfacts を DuckDB に取り込み、企業の成長性（前年比・5年 CAGR）を比べる Rust のツール。
構成は README.md を参照。

## 完了の条件

```bash
./scripts/loop.sh
```

が **終了コード 0** で終わること。`cargo test` も含めて全部このスクリプトが回す。
ログは `data/loop.log` に残る。FAIL の行が「何がどうずれたか」を示す。

## 守ること

- `tests/expected.csv` と `tests/allowlist.csv` は**変更しない**。正解やチェックを書き換えて合格させてはいけない。
  正解が間違っていると思ったら、根拠（どの書類のどの数字か）を添えて人に聞く。
- `src/verify.rs` のチェックを消したり緩めたりしない。誤検知だと思ったら人に聞く。
- 1回の変更で直す問題は1つ。直したら毎回 `loop.sh` を回し、FAIL が減ったこと・増えていないことを確かめる。
- 新しい振る舞いには `src/*.rs` の `#[cfg(test)]` にユニットテストを足す。テスト用の JSON は `tests/` に小さく作る。
- ループの中では Nebius を呼ばない（`loop.sh` が `NEBIUS_API_KEY` を外している）。
- `tag_map.csv` を手で書き換えない（ループは `data/tag_map_loop.csv` のコピーを使う）。
- `data/` はコミットしない。SEC へのアクセスが必要なら、勝手にダウンロードせず人に頼む。
- SEC へのアクセスは `SEC_USER_AGENT` を使う。別名の環境変数や既定値を作らない。
- 「人が確認したこと」の節は人だけが書く。AI は書き足さない。
- `scripts/check_protected.sh` が、Claude のコミット（メッセージに "Co-Authored-By: Claude" を
  含むもの）が守るファイルやこの節を変えていないかを確かめる。`.github/workflows/ci.yml`
  （main への push ごと）と `nightly.yml`（最初に、直近20コミット）が実行し、`loop.sh` は
  そのチェック自体のテスト（`scripts/test_check_protected.sh`）を回す。
- 3回試して同じ FAIL が直らないときは、止まって、分かったことと仮説を人に報告する。

## 済んだこと（2026-12-27）

1〜6 はすべて対応済み：単位の選び方、株式分割の補正、符号が変わるときの前年比、
売上の優先順（Revenues が先頭）、IFRS の RevenueFromContractsWithCustomers、
companyfacts にない年を XBRL インスタンス文書から補う処理（src/xbrl.rs）。

User-Agent の環境変数も対応済み：`SEC_USER_AGENT` に統一し、`EDGAR_GROWTH_USER_AGENT` と
連絡先のない既定値は削除。全リクエストが同じ `xbrl::Fetcher`（1秒に10回未満に間隔を空ける）を通り、
空のときはオンライン取得の前に止まってエラーを出す（`--xbrl-offline` のときは不要）。

ingest が会社を理由も出さずに skip していた件も対応済み：原因は `fy`/`fp` ではなく、companyfacts の
`cik` フィールドが一部の会社（2026-12-27 の companyfacts.zip で 21,115 社中 6,014 社、うち 2,199 社は
company_tickers.json に載っている上場企業）で数値ではなく引用符付き文字列（例: `"0000005007"`）に
なっていたこと。`facts.rs` の `cik` に数値・文字列どちらも受け付ける `deserialize_with` を足して解決。
あわせて、読めなかった会社を serde のエラー種類ごとに集計し、最初の5件をファイル名・エラー全文付きで、
上場企業の内訳とともに ingest の最後に出すようにした（`src/main.rs` の `skip_reasons` / `skip_examples` /
`skipped_listed`）。

Nebius が内訳や「その他」の項目を operating_income として選んでしまう件も対応済み：
`metrics.rs` の各指標に `exclude`（Nonoperating / Discontinued / DisposalGroup / Dividends を含む、
および頭が Other のタグ）を足し、`facts::candidates` で外すようにした。外した結果、候補が0件なら
そもそも LLM に聞かない。`llm.rs` のスキーマを `{"reason": string, "tag": enum}`（reason が先）にし、
プロンプトに「内訳や『その他』の項目、セグメントの値は選ばない。当てはまらなければ NONE が正しい」と
明記。`tag_map.csv` に `reason` 列を追加（旧ファイルに無くても `#[serde(default)]` で読める）。
`tests/llm_expected.csv`（人が決めた正解の5行、AI は行を足していない）と、それだけを本物の
companyfacts.zip から読んで本物の tag_map.csv を変えずに Nebius に聞く `edgar_growth llm-eval` /
`scripts/llm_eval.sh` を追加（loop.sh からは呼ばない。Nebius を呼ぶので人が自分で実行する）。

llm_eval.sh が AAR CORP の1件目で止まった件も対応済み：
- `max_tokens` を 100→400 に、プロンプトで reason を「1文、40語以内」に制限。応答の `finish_reason`
  が `length`（max_tokens で切れた）のときは、"not JSON" ではなく切れたと分かるエラーを返す。
- `llm-eval` は1件失敗しても止めず、failed に数えて次へ進み、最後に `accuracy: 正解/件数 (失敗数 failed)` で出す
  （ingest はもともと1ジョブずつ Ok/Err を見ていたので対応済みだった）。
- `llm-eval` は ingest と同じ `llm_candidates`（= `facts::candidates(f, m, 20)`）を使い、両者が候補の
  作り方で食い違わないことをテストで確認（`main.rs` の `llm_candidates_is_facts_candidates_with_cap_20`）。
  候補が0件の行は Nebius を呼ばず「NONE（候補なし、ルール）」として判定する。
- `llm-eval` の出力に、各件で実際に LLM へ送った候補一覧を出すようにした（reason の作り話を人が見抜けるように）。

`ingest --dump-jobs <path>` を追加：LLM に聞く予定の（会社, 指標）を全件、LLM を呼ばずに CSV へ書き出す。
候補は llm_candidates() と同じもの（候補0件の行はそもそも jobs に入らないので書き出されない）。
列は cik, ticker, company, metric, candidates（候補ごとに taxonomy:tag/label/最新の年次の値/単位/期末、
候補同士は `|` でつなぐ）。`db::load_tickers` の戻り値を CIK の集合から CIK→ticker の `HashMap` に変更。

新しい20件（18/20）で見つかった「近いものを選ぶ」問題も対応済み：
- プロンプトに「近いもの・代わりになるものは選ばない。指標そのものでなければ NONE」を追加。
- スキーマを `{"reason": string, "is_exact": boolean, "tag": enum}` に変更。`is_exact` が false なら
  `tag` が何であっても effective な答えは NONE にする（`llm::Choice`）。`tag_map.csv` に `is_exact` 列を追加
  （旧ファイルも `#[serde(default)]` で読める）。
  - ついでに見つけたバグ：serde_json の既定の `Map` は `BTreeMap`（挿入順を保持しない）なので、
    スキーマの `properties` は実際には常にアルファベット順で送られていた。`reason` を先に出させる
    狙いは「reason」「tag」の2つだけのときはアルファベット順とたまたま一致していただけで、
    保証されていなかった。Cargo.toml で serde_json に `preserve_order` を付けて直した
    （実際にシリアライズした文字列で `reason, is_exact, tag` の順になることをテストで確認）。
- `metrics.rs` の候補ルールを追加：operating_cash_flow はタグ名に `cash` を含むものだけ（`require`）、
  eps_diluted は単位が `.../shares` のものだけ・`InvestmentCompany` で始まるタグを除外
  （`exclude_prefix`）、revenue は `proceeds`/`payments`/`gainloss`/`gainslosses` を含むタグを除外、
  operating_income は `noninterestincome` を含むタグを除外（`exclude` に追加）。
- `llm-eval` の最後に、正解率に加えて precision（タグを答えた件のうち正しかった割合）・recall（正解が
  タグの件のうち当てた割合）を出すようにした。

`llm-eval` を正解の付いていない問題にも使えるようにした：
- `--expected <path>` は元々あった（既定は `tests/llm_expected.csv` のまま）。
- `expected` 列が `?` の行は、LLM には聞くが採点しない。got・match・reason・送った候補だけ出し、
  accuracy / precision / recall の計算（分母・分子とも）から外す。
- `--out <path>` を追加：1件ごとの結果（cik, ticker, company, metric, got, match, reason,
  candidates）を CSV にも書き出す。`--tickers <path>`（company_tickers.json）も追加、無ければ
  ticker 列は空。`db::load_tickers` から DB を触らない `db::read_ticker_map` を切り出して使っている。

新しい100件（llm_expected.csv が計55件に）で見つかった5件の間違いも対応済み：
- `ifrs-full:RevenueAndOperatingIncome`（NatWest、UBS が `operating_income` として選んでしまった。
  名前に反して収益の合計で、営業利益ではない）を `metrics.rs` の `operating_income` の候補から
  除外（`EXCLUDE_OPERATING_INCOME` に `revenueandoperatingincome` を追加）。`revenue` の優先順
  リストの最後には足した（一部の銀行が素の revenue タグの代わりにこれを出すときの最後の手段）。
- `is_exact: bool` を `match: "exact" | "component" | "approximation"` の3択 enum に置き換えた
  （`llm::Match`）。exact 以外は effective な答えを NONE にする点は前の `is_exact=false` と同じ。
  component は「指標の一部」（収益の一部、セグメントなど）、approximation は「近いが別の指標」。
  プロンプトに両方の定義と、特定の種類の収益（`RevenueFrom…`）はそれが会社の唯一の収益だと
  候補から読み取れる場合だけ exact、という説明を追加（BW LPG、Telefônica Brasil、
  Banco Santander-Chile のような「収益の一部を収益の合計として選ぶ」間違い対策）。
  あわせて、継続事業の希薄化後 EPS は eps_diluted として exact という方針（下記）もプロンプトに
  明記。`tag_map.csv` の `is_exact` 列は `match` に置き換え（古い `is_exact` 列の値は読み捨て、
  欠けていれば `Approximation` にデフォルトする点も前と同じ）。`tests/llm_expected.csv` は変更
  していない。

llm_eval.sh の出力で見出しと詳細がずれて見えた件も対応済み：
- 原因はコードの印字順そのもの：各行で「candidates sent / human reason / llm reason」を
  見出し（cik, expected, got）より先に print していたため、上から読むと見出しの直後に次の行の
  詳細が来るように見えていた（CIK 1831631 = loanDepot の下に別の会社の理由が出て見えたのはこれ）。
  `main.rs` に `report_lines()` を切り出し、見出しを必ず最初に出すよう直し、見出し・詳細のすべての
  行に cik を入れた。`report_lines_puts_the_header_first_and_tags_every_line_with_its_own_cik` /
  `report_lines_do_not_bleed_into_the_next_row` で確認。
- match による判定（exact 以外は NONE）がその行自身の LLM 応答を使っていることは
  `evaluate_row_uses_this_rows_own_llm_response_when_exact` /
  `_when_component` で確認した。`llm::Choice` に `raw_tag`（モデルが実際に挙げた tag 名、
  match に関わらず保持）を追加——以前は tag が exact でないと `tag: None` で生の名前が消えていた。
- llm-eval を ingest と同じ順（tag_map → 優先順リスト → LLM）に直した：`main.rs` に
  `evaluate_row()` を切り出し、tag_map にあればそれを使い（`--tag-map`、既定 tag_map.csv、
  読むだけで書き込まない）、なければ優先順リストで解決できるか試し、どちらも駄目なときだけ
  候補を作って LLM を呼ぶ。tag_map／優先順リストで決まった行は LLM を呼ばない
  （`evaluate_row_prefers_tag_map_and_never_calls_llm` /
  `evaluate_row_falls_back_to_priority_list_before_the_llm` が、呼んだらパニックする
  クロージャで確認）。`--out` の CSV は `cik, ticker, company, metric, source, raw_tag,
  raw_match, final, reason, candidates` の列に変更（source は tag_map/priority/rule/llm）。
- ingest の並列処理（`run_llm`）も確認した：各ワーカーはキューから取った job を自分だけが
  持ったまま `llm.choose` を呼び、`(job, 結果)` をまとめて push しているので、他のワーカーの
  結果と混ざる余地はもとから無かった（ずれは見つからず）。この構造を `parallel_map()` という
  汎用ヘルパーに切り出してテストしやすくし、`parallel_map_never_pairs_a_result_with_the_wrong_item`
  で、ワーカーごとに待ち時間を変えてわざと順序を崩した上でペアがずれないことを確認した。
  `tests/llm_expected.csv` は変更していない。

llm_eval で7件間違えた件（候補が1つの4件が、reason で否定しながら match=exact を選んでいた）も対応済み：
- `--show-request` を llm-eval に追加：最初に LLM へ聞く行で、実際に送る JSON リクエストをそのまま
  表示し、`tag` の enum に `"NONE"` が入っているかも出す（`build_request` は候補IDに加えて常に
  `NONE` を押し込んでいるので、確認の結果は「入っている」。戻す必要はなかった）。
- `match` の enum に `"none"`（候補のどれも、指標ではなく・一部でもなく・近い指標でもない）を追加
  （`llm::Match::None_`、順番は変わらず reason → match → tag）。none も component/approximation と
  同じく effective な答えは NONE にする。プロンプトに「reason で『〜ではない』『別の指標』と
  書いたなら match は none にする。候補が1つでも、それだけの理由で exact や component を選んでは
  いけない」と明記（候補1件の4社が、reason で正しく否定していたのに唯一の候補を exact にしていた
  件への対策）。`match` 列が無い・読めない古い行は従来通り `Approximation` にデフォルトする
  （none がデフォルトだと「人が確認したこと」の「LLM のタグは承認なしで使う」方針に反して
  安全側に倒しすぎる、という理由ではなく、後方互換のため——none は新しい積極的な分類であって、
  デフォルトの受け皿ではない）。
- その行自身の LLM 応答の `match` を使っている点（`evaluate_row` 経由、並列時も含む）は前回すでに
  `evaluate_row_uses_this_rows_own_llm_response_when_exact` / `_when_component` で確認済みだった
  ので変更なし。`parse_choice_treats_none_tag_as_none` を追加して `none` も同様に確認した。
- `metrics.rs` の優先順リストに追加：revenue は `Revenues` の直後に `RevenuesNetOfInterestExpense`
  （Banco Santander-Chile 対策。`tests/sample_bank.json` で優先順リストから直接解決されることを
  `revenue_resolves_revenuesnetofinterestexpense_via_priority_list` で確認）。eps_diluted は
  既存の3タグの後に、純利益ベースを先・継続事業ベースを後の順で
  `NetIncomeLossNetOfTaxPerOutstandingLimitedPartnershipUnitDiluted`、
  `IncomeLossFromContinuingOperationsPerDilutedShare`、
  `DilutedEarningsLossPerShareFromContinuingOperations`（ifrs-full）、
  `IncomeLossFromContinuingOperationsNetOfTaxPerOutstandingLimitedPartnershipUnitDiluted` を追加。
  `tests/llm_expected.csv` は変更していない。

revenue では LLM を使わない方針（上記「人が確認したこと」）も対応済み：
- `metrics::Metric` に `uses_llm: bool` を追加。`revenue` だけ `false`、他の指標は `true`。
- `ingest`：各 (cik, metric) で、tag_map の行は「その指標が LLM を使う」か「`source=manual`」の
  どちらかでなければ無視する（leftover の `source=llm` の revenue 行はこれで無視される）。
  優先順リストでも決まらず、指標が `uses_llm: false` なら、候補を作らず・LLM を呼ばず NONE に
  数える（`llm_disabled_none`）。`uses_llm: true` の指標は従来どおり候補を作り、空でなければ
  jobs に積む（`asked_llm`）。どちらのカウントも `--dump-jobs` のときも含め ingest の最後に
  指標ごとへ出す（`print_llm_stats` / `llm_stats_lines`、0件の指標は出さない）。
- `llm-eval`：`evaluate_row` に同じ tag_map フィルタを適用。優先順リストでも決まらず
  `uses_llm: false` なら `source: "llm_disabled"` を返し、`ask_llm` は呼ばない
  （`evaluate_row_never_asks_the_llm_about_revenue` / `_still_honors_a_manual_tag_map_row_for_revenue`
  / `_ignores_a_leftover_llm_sourced_tag_map_row_for_revenue`）。llm-eval 本体は `source ==
  "llm_disabled"` の行を accuracy/precision/recall の分母からも完全に除外し（`?` 行と同じ
  「failed でも scored でもない」scope ）、最後に指標ごと「skipped: LLM disabled for revenue
  (N rows, not scored)」として件数だけ出す。tag_map・優先順リストで決まる行は従来どおり採点する。
  `tests/llm_expected.csv` は変更していない。

`.github/workflows/nightly.yml` を本番用に直した（ユーザー指示、2026-12-27）：
- SEC からのダウンロード後、実際の ingest の前に `./scripts/loop.sh` を回し、失敗したらそこで
  止まるようにした（loop.sh が target/release/edgar_growth をビルドするので、別の `cargo build`
  ステップは削除した）。`tests/fixtures`（companyfacts JSON と TSM の XBRL インスタンス文書）は
  合計 32MB（50MB 未満）で、もともとコミット済みだったのでそのまま使う。50MB を超えたときのため
  `REFRESH=1 ./scripts/loop.sh` での作り直し方を README に書いた。
- `data/xbrl_cache` を `actions/cache` でナイトリー実行間に残し、本番 ingest に
  `--xbrl-cache data/xbrl_cache`（オンライン取得あり）を付けた。
- `--llm-limit` の既定値を 2000→1000 に（今の約650件の未解決ジョブが1回で全部入る）。
  `workflow_dispatch` の `llm_limit` 入力は既にあったのでそのまま使う。
- ingest の出力を `tee` で `data/ingest.log` に残し、`pass 1:` / `skip reasons:` / xbrl / LLM /
  asked LLM の行だけ抜き出して `$GITHUB_STEP_SUMMARY` に書く別ステップを足した（`if: always()`）。
- `metrics.rs` の `total_assets` も `uses_llm: false` に（revenue と同じ扱い、ユーザー指示）。
  `tag_map.csv` に total_assets の行はもとから無いので、既存データへの影響はなし。
  `tests/llm_expected.csv` の total_assets 2行（どちらも expected=NONE）は、revenue と同様
  `llm_disabled` 扱いになり、採点対象から外れる（これは元から外に出す設計のとおり）。
- `llm-eval` の出力で、`uses_llm: false` な指標（revenue・total_assets）の行は、
  `report_lines()` で "WRONG"（あるいは偶然一致した "OK"）ではなく常に "SKIPPED" と出すようにした
  （採点されない行に OK/WRONG を付けるのは誤解を招くため）。
  `report_lines_shows_skipped_not_wrong_for_llm_disabled_rows` で確認。
- README の GitHub Actions 節を、新しいステップ順（loop.sh ゲート → ingest → summary →
  commit/release）と、必要な Secret（`SEC_USER_AGENT`, `NEBIUS_API_KEY`）・権限
  （Workflow permissions: Read and write、ワークフロー自身の `contents: write`）に合わせて更新。

`.github/workflows/nightly.yml` の1回目の実行が失敗した件も対応済み（2026-12-28）：
- 原因1：`SEC_USER_AGENT` を Download SEC data ステップの env にしか渡していなかったため、
  Ingest ステップの xbrl フェッチャーが「SEC_USER_AGENT is not set」で止まっていた。
  `SEC_USER_AGENT` と `NEBIUS_API_KEY` を job 全体の `env:` に上げ、全ステップから見えるようにした
  （`loop.sh` 自身は内部で `env -u NEBIUS_API_KEY` しているので、job env に NEBIUS_API_KEY があっても
  ループの中では従来どおり呼ばれない）。
- 原因2：`ingest | tee data/ingest.log` が、シェル未指定のステップ既定の `bash -e {0}`（pipefail
  なし）で動いていたため、ingest が失敗してもパイプ全体の終了コードは `tee` のもの（0）になり、
  ステップは成功扱いのまま最後の Smoke test（AAPL が見つからない）まで気づけなかった。
  job に `defaults: run: shell: bash` を足し、全ステップを `bash --noprofile --norc -eo pipefail
  {0}` で動かすようにした。
  あわせて、Ingest の直後に `data/ingest.log` に `pass 1:` の行があるか確かめる専用ステップを
  足した（無ければそこで `exit 1`）——pipefail だけに頼らない二重のチェック。
- `Swatinem/rust-cache` に `cache-on-failure: true` を足した（失敗した実行でもビルドキャッシュを
  残す）。
- `actions/checkout` を v4→v7、`actions/cache` を v4→v6 に上げた（どちらも Node.js 20 が
  2026-09-23 に GitHub Actions から使えなくなった後の最新メジャー版）。

守るファイルのチェック（`scripts/check_protected.sh`）を足した（ユーザー指示、2026-12-28）：
- 与えられた `git rev-list` の範囲のコミットのうち、メッセージに "Co-Authored-By: Claude" を
  含むもの（= Claude が作ったコミット）が、`tests/expected.csv` / `tests/allowlist.csv` /
  `tests/llm_expected.csv` / `src/verify.rs` のいずれか、または CLAUDE.md の「人が確認したこと」
  節（実際のファイルでは「## 」無しの平文見出し。次の「## 」見出しまでが節）を変えていたら、
  コミットとファイル名を出して exit 1。人のコミットは対象外——何を変えても通る。
  `REPO_DIR` 環境変数で対象リポジトリを切り替えられる（テスト用）。
- 実装でハマった点：このマシンの `awk` は mawk で、UTF-8 を1文字として扱わない。見出し行
  「人が確認したこと：」の末尾コロンを `[:：]?` という文字クラスで拾おうとしたところ、多バイト
  文字の途中バイトでブラケット式が壊れ、見出し自体にマッチしなくなった（`.` や文字クラスを
  多バイト文字に使わないのが安全。固定文字列の前方一致はバイト単位の比較として正しく動く）。
  見出しの前方一致だけを見る実装に直した。
- `scripts/test_check_protected.sh` を追加：一時 git リポジトリを作り、Claude のコミットが
  守るファイル／節を変えたら exit 1 に、同じ変更でも人のコミットなら exit 0 になることを
  8パターン（CSV、verify.rs、守られていないファイル、CLAUDE.md の守られていない節／守る節の
  書き換え／書き足し、親の無い最初のコミットを含む範囲）で確認。`loop.sh` から呼ぶ
  （これ自体は git リポジトリを一時ディレクトリに作るだけで、本物の tag_map.csv や companyfacts
  には触れない）。
- `.github/workflows/ci.yml` を新規追加：main への push のたびに、`github.event.before..after`
  の範囲で `check_protected.sh` を回す（before が無い＝新しいブランチのときは直近20コミット）。
- `nightly.yml` の最初（checkout の直後、他の何より前）にも同じチェックを直近20コミットに対して
  追加。どちらの workflow も、範囲を正しく辿れるよう checkout を `fetch-depth: 0` にした。
- CLAUDE.md の「守ること」に、このチェックの存在を1行足した。

検索画面・段階1（データ）を足した（ユーザー指示、2026-12-28）：
- `ingest --submissions <zip>` を追加（`src/submissions.rs`）。submissions.zip の中の、各社の
  トップレベルの `CIK##########.json` だけを CIK で直接 `by_name` 探索して読む——
  `CIK##########-submissions-001.json` のような続きファイルは名前を作ることすらしないので、
  そもそも開かれない（`tests/fixtures/submissions/` に続きファイルのダミーを1つわざと混ぜて、
  壊れた中身でも `cargo test`/`loop.sh` が通ることでこれを確かめている）。
  `sic`・`sicDescription`・`exchanges`（複数可、`null` 混在あり）を読み、`exchanges` は
  非空のものだけカンマ区切りにする（`Submission::exchange()`）。
- `companies` テーブルに `sic`・`sic_description`・`exchange`（VARCHAR、`--submissions` 無し・
  該当なしなら NULL）を追加。`companies.parquet` にも同じ3列を足した。
- `peers` テーブルと `src/peers.rs` を追加：上場企業（`tickers` にある）で直近3年以内（厳密には
  `CURRENT_DATE` から 1096 日以内。DuckDB は `DATE - INTERVAL 3 YEAR` を直接は解釈しないので
  `date_diff('day', ...)` で書いた）に年次値がある会社ごとに、同じ4桁 SIC → 足りなければ
  3桁 → 2桁の順に候補を広げ、その中で総資産の log 差が小さい順に最大4社を選ぶ
  （`peers::compute_peers`、自分自身は候補から除外、総資産が無い・0以下の会社は候補にも対象にも
  ならない）。列は cik, peer_cik, rank, level（sic4/sic3/sic2）, sic_used（実際にマッチした
  SIC prefix）。`export` に `peers.parquet` を足した。
- `verify` に `peer_self`（自分自身が peer に入っていないか）・`peer_sic`（peer の実際の SIC が
  `level` の主張する範囲に本当に入っているか）を追加。
- `tests/fixtures/submissions/` に5社分（AAPL 3571, MSFT 7372, WMT 5331, JPM 6021, TSM 3674）を
  手書きで作成（SEC へはアクセスしていない）。5社とも SIC の先頭2桁まで互いに異なるため、
  `loop.sh` の中では `peers` は意図的に0件になる——同業ペアが無い5社なので、widening の挙動
  そのものは `src/peers.rs` のユニットテスト（4桁で足りる・3桁まで広げる・2桁まで広げる・
  資産が無い候補/対象は除外・マッチが無ければ0件、の5パターン）と、`src/db.rs` の
  `build_peers_links_same_sic_companies_by_asset_closeness`（同じ4桁 SIC の2社を実際に
  DuckDB へ入れて確認）でカバーした。`verify` の2チェックも `src/verify.rs` の
  `peer_checks_catch_self_peer_and_sic_mismatch` で、自己ペア1件・SIC不一致1件を手で
  `peers` テーブルに入れて FAIL することを確認。
- `loop.sh` は `tests/fixtures/submissions/CIK*.json` から `data/fixtures_submissions.zip` を
  作り、ingest に `--submissions` で渡す（続きファイルのダミーもこの glob で一緒に zip に
  入るが、上記の理由で無害）。`nightly.yml` は `data/submissions.zip` も SEC からダウンロード
  し、本番 ingest に渡す。

検索画面・段階2（画面）を足した（ユーザー指示、2026-12-28）：
- `src/db.rs` に `write_meta()` を追加：`export` のたびに companies 件数と生成時刻（RFC3339）を
  `meta.json` として export 先に書く。`ingest` の2箇所の `export_parquet` 呼び出しの直後に
  呼ぶよう `src/main.rs` を直した。`loop.sh` の ingest に `--export data/loop_export` を足し、
  実際の5社分の Parquet（companies/growth/summary/peers.parquet + meta.json）を毎回作る。
- `site/`（ビルド不要の静的ページ）を新規作成：`index.html`・`style.css`・`app.js`・
  `queries.js`。画面が使う SQL は全部 `queries.js` に集め（`search`・`company`・`peers`・
  `metricsTable`・`series` の5本）、`app.js` は `{placeholder}` をプレーンな整数（CIK、
  事前に `assertPlainInt` で検証）か、検索語を SQL 文字列リテラルとしてエスケープした
  ものにしか置き換えない（自由入力がそのまま SQL に混ざる経路はこれしかなく、エスケープ済み）。
  ブラウザ内の DuckDB-WASM（`@duckdb/duckdb-wasm@1.32.0`、jsDelivr の `+esm` 経由。`1.29.2` が
  Snyk の言う侵害済みバージョンで npm から削除済みであることを `npm view` で直接確認した上で、
  実在して nonflagged な最新安定版 1.32.0 に固定）が `site/data/*.parquet` を読む。グラフは
  uPlot 1.6.32（1本だけ）。
- 機能は指示通り：ティッカー／社名検索、1社選ぶと `peers` から同業最大4社を自動追加し
  「Same industry: SIC ...」のラベルを出す、外す／足す（最大5社）、指標ごとの表（直近値＋通貨・
  期末・YoY・5年CAGR、値がなければ "No data"）、選んだ指標の推移グラフ（最初の共通年を100とした
  指数、または前年比の棒グラフに切替）、`meta.json` 由来の更新日表示、SEC EDGAR 出典と
  「投資の助言ではない」の注記。
- ハマった点（ブラウザで実際に動かして見つけた）：DuckDB-WASM が返す DATE 列（period_end /
  latest_end）は "YYYY-MM-DD" 文字列ではなく、unwrap 後は epoch ミリ秒の数値として届く。
  `String(value).slice(0,4)` で年を取り出していたコードは「1790380800000」のような値の先頭4桁
  を誤って年として扱っていた（表の期末表示とグラフの年軸の両方が壊れていた）。`toDateStr`/
  `toYear` ヘルパー（1e10 を閾値に「大きければミリ秒、そうでなければ日数」と判定）を追加して
  直した。グラフの年軸ラベルも uPlot の既定の桁区切り表示（"2,008"）を素の数値表示に直した。
  uPlot の棒グラフ（前年比モード）は複数系列を同じ x 位置に重ねて描く仕様で、2社以上選ぶと
  手前の棒が奥の棒を隠すため、棒の塗りを半透明にして両方見えるようにした（枠線は不透明のまま）。
  これらはブラウザで実際に動かして（`python3 -m http.server -d site`、loop.sh の
  `data/loop_export` を `site/data` にコピー）見つけた。
- `site/queries.js` の5本の SQL は、書き写さず同じファイルから正規表現で読み出して、
  `loop.sh` が作った5社分の Parquet に対してそのまま実行するテスト
  `scripts/test_site_queries.py`（Python の `duckdb` パッケージ）を追加し、`loop.sh` に
  `== site queries` として組み込んだ（`peers` は5社とも業種が異なるため0件が正解——クエリが
  エラーなく走ることだけを確認し、0件を失敗にしない）。
- README に「Search screen (site/)」節を追加（手元で見る手順：`site/data` に Parquet と
  meta.json をコピーして `python3 -m http.server -d site`）。
- `nightly.yml` に Release の後段として Cloudflare Pages へのデプロイを追加：
  `site/data` に Parquet と `meta.json` をコピーし、各ファイルが 25MiB 未満か確認してから
  （超えていれば止める）、`wrangler pages project list --json` で `edgar-growth` プロジェクトの
  有無を確認し、無ければ `wrangler pages project create --production-branch main` で作り、
  `wrangler pages deploy site --project-name=edgar-growth --branch=main` でデプロイする
  （`deploy` 単体でもプロジェクトは自動作成できるが、存在しない場合は対話プロンプトが出て
  CI では失敗するため、先に確認・作成する方針にした——Cloudflare の公式ドキュメントで確認）。
  必要な Secret `CLOUDFLARE_API_TOKEN`（Account / Cloudflare Pages / Edit 権限）・
  `CLOUDFLARE_ACCOUNT_ID` を README に追記。
- `.gitignore` に `site/data/*.parquet`・`site/data/meta.json` を追加（`data/` と同様、
  生成物でありコミットしない）。

同業の選び方とティッカーの3つの問題を直した（ユーザー指摘、2026-12-28）：
- ティッカーが1社1つしか残らない件：`db::read_ticker_map`（`company_tickers.json` を
  `HashMap<String, TickerEntry>` に deserialize していたため、同じ CIK の複数行——JPM の普通株
  "JPM" と優先株 "JPM-PD"——が collapse し、生き残る方はファイルの順序に関係なく不定だった）を
  削除。`db::read_ticker_entries`（`serde_json::Map`——Cargo.toml に元々ある `preserve_order`
  のおかげでファイル順を保つ——で読む）と、CIK ごとに「代表のティッカー」を1つ選ぶ
  `db::primary_tickers`（ファイルで最初に出てくる行のティッカーを使うが、ハイフンを含むもの
  ——優先株など——はハイフン無しのものがほかにあれば後回しにする）に置き換えた。
  `companies` テーブルに `primary_ticker` 列を追加し、`tickers` テーブルは
  （代表だけでなく）`company_tickers.json` の全ティッカーを保持するように変更。
  `export_parquet` の `companies.parquet` は `primary_ticker` を `ticker` 列として出し
  （以前は `tickers` と LEFT JOIN していたため、1ティッカー1行で会社が重複して出ていた）、
  新しく `tickers.parquet`（ticker, cik の全件）も export に追加。`site/queries.js` の
  `search` クエリは `tickers` を `EXISTS` で引いてどのティッカーでも見つかるようにしつつ、
  表示する `ticker` 列は `companies.primary_ticker` のまま（代表のティッカーで統一表示）。
  `tests/fixtures/company_tickers.json` に JPM-PD を JPM より先に挿入し、
  `scripts/loop.sh` のフィクスチャ生成もティッカー文字列ではなく CIK で全件拾うよう直した上で
  JPM-PD を無条件に1件追加（`REFRESH=1` でも regression が再現するように）。
  `scripts/test_site_queries.py` に、"JPM-PD" で検索して cik 19617 が見つかり、表示は "JPM" に
  なることを確かめる専用チェックを追加。`src/verify.rs` に `ticker_search`
  （tickers にある AAPL/MSFT/JPM/GOOGL/BRK-B が、存在するものについてはその会社の
  `primary_ticker` が必ず設定されている——site の検索条件 `c.ticker IS NOT NULL` を満たす——か
  確認するチェック）を追加。これは**まだ `src/verify.rs` に書いただけで、この回のコミットには
  含めていない**（ユーザー指示：verify.rs の変更は書くだけでコミットしない）。
- 規模の比較に通貨が混ざる件：`data_static/fx_usd.csv`（列は currency, usd_per_unit, as_of,
  source。人が作る前提で、今はヘッダーだけ）を読む `src/fx.rs` を新規追加
  （`fx::load` は USD を常に 1.0 として扱う）。`peers.rs` の `CompanyInfo.assets_usd` を
  `Option<f64>` から `Option<AssetUsd>`（`Known(f64)` / `UnknownCurrency` の2値）に変更し、
  レートが無い通貨の会社は「同業の候補にはなるが、同じ SIC 範囲内では常に最後に回る」
  （距離0扱いで cik の若い順にのみ並ぶ）ようにした。`revenue_usd: Option<f64>` も
  `CompanyInfo` に追加（重複排除で使う、下記）。`db::build_peers` は `fx_rates` を受け取り、
  総資産・売上を USD に変換してから `peers::compute_peers` に渡し、レートが無かった通貨と
  会社数を `BTreeMap<String, usize>` で返す。`ingest` の最後にこれを出力
  （`peers: no fx rate for N currencies: ...`）。`--fx <path>` という CLI オプションを追加
  （既定 `data_static/fx_usd.csv`）。loop.sh のフィクスチャ5社のうち TSM（台湾ドル）だけが
  レート無しとして扱われることを実際の ingest 出力で確認した。
- 同じ会社が2回入る件（AAPL の同業に Dell Technologies と子会社の Dell International
  L.L.C. の両方）：`peers.rs` に `near_duplicate`（総資産・売上のどちらも USD 換算で1%以内なら
  同じ事業の二重計上とみなす。片方でもデータが無ければ重複とは判定しない＝fail open）を追加。
  候補を採用する際、ターゲット自身、またはすでに選んだ同業のどちらかと重複していれば、
  候補を消費せずスキップする（`compute_peers` の `near_duplicate(t, c) ||
  chosen.iter().any(...)`）。ユニットテストを4本追加（ターゲット自身との重複、
  すでに選んだ同業との重複、総資産だけ近くても重複にならないこと、売上データが無ければ
  誤判定しないこと）。
- 画面の前年比の棒グラフが会社間で重なって見える件：`site/app.js` の YoY 描画を、
  uPlot の bars プラグインが全系列を同じ x 位置に描く仕様を逆手に取り、年ごとに会社の数だけ
  x 位置をずらした「結合 x 軸」（`year + (companyIndex - (n-1)/2) * slot`）に書き換え、
  横に並ぶようにした。軸ラベルは `axes[].splits` を上書きして各グループの中心（元の年）にだけ
  出すようにした（半透明の塗りで隠す前回の応急処置は不要になり削除）。

全社で確かめて見つかった、上場していない会社が同業に入る件も対応済み（ユーザー指摘、2026-12-28）：
- `db::build_peers` の候補プール（`pool`）がこれまで `companies` 全件（`listed`/`recent` による
  絞り込みなし）だったため、`targets`（比べられる側）には適用していた「上場していて直近3年以内の
  年次値がある」という条件が、候補側には一切かかっていなかった。これにより、ティッカーの無い
  子会社（AAPL の同業に出た Dell International L.L.C.）や、ティッカーの無い古い届け出だけの
  CIK（GOOGL の同業に出た、2015年の持株会社再編より前の "Google Inc."）が、総資産さえ近ければ
  同業候補に選ばれてしまっていた。`pool` にも `targets` と同じ `listed && recent` の絞り込みを
  適用して直した。あわせて `listed` の定義を `EXISTS (tickers 内に行がある)` から
  `companies.primary_ticker IS NOT NULL` という列の直接参照に変更（`tickers` に行はあっても
  代表のティッカーが付かないケースは現状起きないはずだが、「代表のティッカーがある」という
  ユーザーの要求によりストレートに対応させた）。`src/db.rs` にユニットテストを追加：
  ティッカーが無い会社・直近データが無い会社（総資産は一番近い）が、両方とも候補からも
  ターゲットからも外れ、残った1社だけが同業として選ばれることを確認
  （`build_peers_excludes_tickerless_and_stale_candidates_even_when_closest`）。
- `src/verify.rs` に `peer_ticker`（peers の各行の peer 側に primary_ticker が付いているか）
  チェックを追加。これは**まだ `src/verify.rs` に書いただけで、この回のコミットには含めていない**
  （ユーザー指示：verify.rs の変更は書くだけでコミットしない）。
- `ingest` の「レートが無かった通貨」の出力を `ARS: 13 companies`（行末が "companies" になり
  grep で見落としやすい）から `ARS (13 companies)` に変更（`src/main.rs` の
  `print_unknown_currencies`）。

`.github/workflows/nightly.yml` に、本番 ingest のあと・Release と Cloudflare Pages へ上げる前に
`verify` を回す段を足した（ユーザー指示、2026-12-28）：
- 新しい "Verify production data" ステップで `edgar_growth verify --db data/edgar.duckdb
  --expected tests/expected.csv --allowlist tests/allowlist.csv` を実行し、`data/verify.log` に
  tee する。job の `defaults.run.shell: bash`（`-eo pipefail`）により、FAIL があって `verify` が
  非ゼロ終了すればこのステップ自体が失敗し、`if: always()` の付いていない後続のステップ
  （Commit tag_map.csv、Release、Cloudflare Pages デプロイ）はすべて実行されずに止まる。
  loop.sh が tests/expected.csv の5社フィクスチャに対してすでに回しているのと同じチェックを、
  今度は実際の全件データに対して回す形。
- 次の "Write verify summary" ステップ（`if: always()`、FAIL で前段が失敗しても必ず実行）が、
  `data/verify.log` から `FAIL`/`WARN`/`ALLOW`/最後の `verify: N passed, M FAIL, K WARN, ...`
  行を抜き出して `$GITHUB_STEP_SUMMARY` に書く（"Write ingest summary" と同じ、grep で抜き出す
  やり方）。WARN の件数は、この最後の `verify:` 行の中に含まれる形で Summary に出る。

nightly の "site queries" が Python の `duckdb` が無くて落ちた件も対応済み（ユーザー指摘、
2026-12-28）：手元ではすでに `pip install` 済みだったため気づかなかった。
- `scripts/requirements.txt` を新規追加（`duckdb==2.0.1` のみ、バージョン固定）。
- `scripts/loop.sh` の最初（check_protected より前）に `python3 -I -c "import duckdb"` で確認する
  `== python requirements` ステップを追加。無ければ「pip install -r scripts/requirements.txt を
  実行してください」と出して exit 2（準備不足の既定の終了コード）。`duckdb` の無い venv を作って
  実際にこのメッセージと exit 2 が出ることを確認した。
- `.github/workflows/nightly.yml` に `actions/setup-python@v5`（3.12）+
  `pip install -r scripts/requirements.txt` を、loop.sh を呼ぶより前に追加。
- README の「Dev loop」節に `pip install -r scripts/requirements.txt` を追記し、
  「GitHub Actions setup」の手順一覧も新しいステップ順に合わせて更新。

画面（site/）の検索・比較の操作を変更した（ユーザー指示、2026-12-28）：
- 上の検索欄で会社を選ぶと、比較を常にリセットする（`setAnchorCompany()`。選んだ会社＋同業
  最大4社で作り直す。Clear ボタンは作っていない）。比較に足すだけの操作として「+ Add」ボタンを
  新設：押すと検索パネルが開き、選ぶと `addCompany()` が（重複・5社上限チェックの上）現在の
  比較に1社追記するだけで、既存の選択はリセットしない。両方とも同じ `runSearch(q, resultsEl,
  onSelect)` を共有し、呼び出し側だけ出し分ける。
- 見ている会社を `?t=TICKER,TICKER,...`（代表のティッカー、`companies.ticker`）として URL に持つ
  ようにした。比較が変わるたびに `updateUrl(push)` が `history.pushState`/`replaceState` を呼び、
  ページ読み込み時と `popstate`（戻る・進む）で `restoreFromUrl()` が URL から比較を作り直す。
  `site/queries.js` に `byTickers`（代表のティッカーの一覧から会社を引く）を新設し、
  `scripts/test_site_queries.py` に対応するチェック（`byTickers` 自体、および未知のティッカーが
  黙って外れることを確認する `by_tickers_skips_unknown`）を追加した。URL に知らないティッカーが
  あれば、見つかった会社だけ読み込み、`#notice` に短い注意（"Unknown ticker: ... — skipped."）を
  出す。`restoreFromUrl()` の最後で必ず `updateUrl(false)`（履歴を増やさず URL を正規化）を呼び、
  重複・未知・上限超えのティッカーを URL からも落とす。
- 指標の選択（`currentMetric`）は、比較を変える3つの操作（上の検索・+Add・×で外す・URL 復元）の
  どれでも触っていないので、切り替えても残る。
- ブラウザで実際に動かして確認（`python3 -m http.server -d site`、loop.sh の
  `data/loop_export` を `site/data` にコピー）：AAPL 選択→同業なし（5社フィクスチャは業種が
  バラバラなので想定通り）、+Add で MSFT 追記（AAPL は残る）、指標を Net income に変更、上の検索で
  TSM を選ぶと比較が TSM 1社にリセットされる一方 Metric は Net income のまま、ブラウザの「戻る」
  で `?t=AAPL,MSFT` に戻り表・グラフも復元、`?t=AAPL,NOPEXYZ` を直接開くと AAPL だけ読み込まれ
  "Unknown ticker: NOPEXYZ — skipped." が出て URL は `?t=AAPL` に正規化される——をすべて確認した。
  コンソールエラーなし。
- `.github/workflows/deploy-site.yml`（新規、`workflow_dispatch` のみ）を追加：
  `check_protected.sh` を最初に回したあと、`data-latest` リリースから Parquet と `meta.json` を
  `gh release download` で取得し（`meta.json` は今の nightly.yml では `out/*.parquet` しか
  アップロードしていないため、実際には毎回「無い」側の分岐を通る）、無ければ
  `gh release view --json publishedAt` でリリースの公開日時だけを持つ `meta.json` を作る。
  ファイルサイズを 25MiB 未満か確認（nightly.yml と同じチェック）したあと、nightly.yml と同じ
  手順で Cloudflare Pages にデプロイする。データの取り込みや loop.sh は回さない。
  `site/app.js` の `loadMeta()` を、`company_count` が無い `meta.json` でも日付だけの行
  （"Data updated ..."、会社数は省略）を出すように直した（この新しい合成 meta.json のため）。
  README に「Redeploying just the site」節を追加。

nightly.yml の Release アップロードに meta.json を足した（ユーザー指示、2026-12-28）：
- 「Publish Parquet to release」ステップ（「Publish Parquet and meta.json to release」に改名）が
  `out/*.parquet` に加えて `out/meta.json` も `data-latest` リリースへ上げるようにした。
- `deploy-site.yml` の「meta.json が無ければ公開日時から作る」処理はそのまま残した
  （コメントを、今後起きるのはこの変更より前に作られた古いリリースに対してだけ、という説明に
  直した）——今の nightly.yml 実行後は通らない分岐になるが、捨てずに後方互換として残す。

Cloudflare Pages の「A project with this name already exists. [code: 8000002]」での失敗を
直した（ユーザー指摘、2026-12-28）：
- 原因：nightly.yml と deploy-site.yml それぞれに書いていた「`wrangler pages project list` で
  無ければ作る」処理が、list と create の間に別の実行（nightly と deploy-site の競合、あるいは
  同じ実行内の再試行）がプロジェクトを作ってしまう競合に弱く、create が 8000002（すでにある）を
  返したときにそれをエラーとして扱っていた。
- `scripts/deploy_pages.sh`（新規）に、プロジェクトの有無を確かめて無ければ作る処理と、
  25MiB のファイルサイズ上限チェックをまとめ、nightly.yml と deploy-site.yml の両方から
  `./scripts/deploy_pages.sh edgar-growth main site` として呼ぶように直した（同じ処理を
  2か所に書かない）。create が exit 1 でも、出力に `code: 8000002` が含まれていればエラーに
  せず続行し（それ以外のエラーでは exit する）、そのあと deploy はそのまま走る。
  サイズチェックは `site/data/*` だけでなく、デプロイするディレクトリ（`site`）全体を
  再帰的に見るよう広げた（Cloudflare の制限自体がデプロイする全ファイルに掛かるものなので、
  以前の `site/data/*` 限定より正確）。
  wrangler の呼び出しは、PATH に `wrangler` があればそれを直接使い（テストで偽の wrangler を
  先頭に置けるように）、無ければ本番同様 `npx wrangler` にフォールバックする。
- `scripts/test_deploy_pages.sh`（新規、`loop.sh` から呼ぶ、Cloudflare へは一切アクセスしない）：
  PATH の先頭に置いた偽の `wrangler` で、(1) プロジェクトがすでにある、(2) 無い（作って
  デプロイ）、(3) create が 8000002 を返す（エラーにせず続行）、(4) create がそれ以外のエラーを
  返す（デプロイせずに止まる）、(5) 25MiB 以上のファイルがあれば wrangler を一度も呼ばずに
  止まる、の5パターンを確認。

TASKS.md「R2 にデータを置き、Pages Functions で配る」の T0〜T5 をすべて終えた（ユーザー指示、2026-12-28）：
データの配信元を GitHub Release から Cloudflare R2 + Pages Functions に移した。
- T0（人が承認・コミット済み）：`scripts/test_r2_serving.py`。`wrangler pages dev`（ローカルの
  R2 の模擬、`--r2 DATA=edgar-growth-data`）を起動し、`loop.sh` の書き出しを模擬 R2 の `latest/`
  に入れた上で、GET・Range（`a-b`・`a-`・`-n` の3形）・HEAD・404・ETag・Cache-Control・
  `site/queries.js` の全 SQL を確認する。実装の前なので FAIL するのが正しい、という前提で
  書いた。`loop.sh` に組み込み（これが FAIL でも下の `verify` は必ず回る——`set +e`/`set -e` で
  囲い、終了コードは最後に合算する）。
- T1：`functions/data/[[path]].js`（新規）。R2（binding `DATA`）の `latest/<ファイル名>` を返す。
  許可するのはちょうど1セグメントの `*.parquet` か `meta.json` だけ（`..` を含む・複数セグメント
  ならそもそも R2 に聞かずに404）。Range（`a-b`・`a-`・`-n`）・HEAD・ETag（R2 の `httpEtag`）・
  `Cache-Control: max-age=300` に対応。
  ハマった点：`/data/../x` が実装前後どちらでも 200 のままだった。原因は Cloudflare Pages の
  既定の「一致するものが無ければ `index.html` を 200 で返す」フォールバック——`../` は
  Functions のルーティングに届く前に解決されてしまい、そもそもこの Function が呼ばれていなかった
  （`params.path` をログに出す最小再現で確認）。`site/404.html` を足すとこのフォールバックが
  止まる（Cloudflare の既定の仕様）ことを確認し、追加して解決。
  あわせて `.gitignore` の `data/` が無名指定（先頭にスラッシュ無し）だったため、新しく作った
  `functions/data/` もこのルールにマッチして追跡対象から外れてしまっていたバグを発見・修正
  （`/data/` に変更。`site/data/*.parquet` 等の個別ルールは変更不要）。
- T2：`wrangler.toml`（新規）に `[[r2_buckets]] binding = "DATA" bucket_name =
  "edgar-growth-data"` を追加。T0 が元々使っていた `--r2=DATA=edgar-growth-data` という CLI
  引数と衝突しない（同じ binding を二重に言っているだけ）ことを、模擬プロジェクトで確認済み。
- T3：`scripts/upload_r2.sh`（新規）。`out/*.parquet` と `meta.json` を `latest/` に、
  duckdb ファイルを `history/<今日の日付（UTC）>/` に上げ、`history/` の 30日より古い日付を
  消す。`wrangler r2 object` には一覧（list）コマンドが無い（get/put/delete のみ）ため、
  実際に何があるかを調べる代わりに、今日の日付から日数を逆算して候補日を計算し、
  idempotent な delete（無い・すでに消した鍵を消してもエラーにならない）を毎回投げる方式に
  した（31〜60日前の30日分を毎回チェックすることで、数回の実行漏れも自然に追いつく）。
  `scripts/test_upload_r2.sh`（新規、偽の wrangler、`loop.sh` から回す）：アップロード対象の
  一覧（`*.parquet`・`meta.json` のみ、他のファイルは無視）、30日の境目（固定した「今日」に対し
  31日前・60日前は消す、30日前・61日前は消さない、ちょうど30件消す）、wrangler のエラーで
  止まること（アップロード側・削除側それぞれ）、の18チェックを確認。
- T4：`nightly.yml`：`verify` の後、Pages へのデプロイの前に `upload_r2.sh` を呼ぶ。
  Parquet を `site/data` にコピーして Pages にまとめて上げていた「Prepare site/data」の
  ステップは削除（画面は `/data/<file>` を R2 から都度読むので、デプロイに含める必要が
  無くなった）。GitHub Release への公開は「決まっていること」通りそのまま継続。
  `deploy-site.yml`：Release から Parquet/meta.json を取ってくる処理そのものを削除（画面だけの
  再デプロイにはもうデータが要らない）。両方とも `deploy_pages.sh` の25MiBチェックは変更なし
  （対象が画面自身の小さいファイルだけになった）。`actionlint`（PyPI の `actionlint-py` の
  wheel——このマシンには curl/wget が無く、GitHub Release のバイナリを直接は取れないため）で
  3つの workflow すべてが通ることを確認。
- T5（このコミット）：README の「Search screen」節を、手元の確認手順も `wrangler pages dev`
  （`--local`/`--persist-to` でローカル完結、Cloudflare には繋がない）を使う形に書き直し、
  実際にその通りコマンドを打ってブラウザで AAPL を検索・選択し、表とグラフが出ることを確認した。
  「GitHub Actions setup」節・「Redeploying just the site」節を T3/T4 の新しい手順に合わせて
  更新（R2 バケットを事前に作る必要がある旨も追記）。

四半期・TTM データを足した（TASKS.md Q0〜Q10、2026-12-28）：
companyfacts から会社ごとに四半期（Q1〜Q3 は10-Q/10-Kの3か月の値、無ければ6か月・9か月累計の差で
補う。Q4 は通期からQ1〜Q3を引いて算出）・TTM（直近4四半期の合計）・前年同期比を作り、
quarterly.parquet として書き出す（1社1指標あたり最新20四半期まで、src/quarterly.rs）。EPSは
Q4・TTMともに常に空欄。20-F提出会社（10-Qを出さない外国企業）は四半期の行が0件。
前年同期比は、最初はquarterly固有の緩い条件（前年同期が0でなければ計算）だったが、全社データで
検証した結果、通期のgrowthビューと同じ決まり（今回・前年同期がどちらも厳密にプラスでなければ空）に
統一した（人が確認したこと参照）。
全社データで検証して見つけた2つの不具合も修正：
(1) 同じ決算年度の数字が別の年の10-Kの比較列で1〜2日ずれたperiod_endで再掲される（52/53週の決算期）
ことがあり、これを別の年度として扱ってしまってQ1〜Q3の行が二重に作られていた——annualの点を5日の
許容でまとめるdedupe_annual()（src/quarterly.rs）で修正。
(2) 決算期を変更した会社（例：cik 1136711は9月→12月決算、1099728・945617も同様）では、直前の
年度末との間が350〜380日でない年度（移行期間）のQ4を引き算で作ると実際の値と合わなくなる——
その年度はQ4を作らない（10-Q由来の3か月の値自体は変更なし）ガードを追加。cik 1136711の実データの
形（9/30決算→92日後→275日後→12/31決算に定着）を模した回帰テストを足した。
正解はtests/quarterly_expected.csv（人が書く・守るファイル）。scripts/test_quarterly.py
（loop.shから回す）が、正解値に加えて上記の不変条件を全行確かめ、--self-testで各構造チェックが
壊すべき箇所だけ壊れたとき（0の前年同期・数日ずれた期末日の2件も含む）にFAILすることも確認する。
src/verify.rsにも同じ不変条件のチェックを足し、全社のnightly実行で回るようにした（人がレビューして
コミット。実際に全社データで取り込み直し、0 FAILを確認済み）。
画面（site/）にAnnual／Quarterly／TTMの切り替えを足し、URLにも残す（外国企業には専用の注記を
出す）。README に「Quarterly and TTM data」節を追加し、「How it works」「Search screen」の各節も
この機能に触れるよう更新した。

運用の改善と銀行の売上（TASKS.md R1〜）：
R1は確認のみで対応済み（2026-12-28）：nightly.yml の concurrency（group: nightly-edgar,
cancel-in-progress: false）は最初のコミットからすでに入っており、「後から来たものは前のものを
止めずに終わるのを待つ」という要件をすでに満たしていた。コードの変更は不要、actionlint・
loop.sh・check_protected.sh で確認しただけ。
R2（公開されていない XBRL を毎回取りに行かない）も対応済み：`src/xbrl.rs` に
`FailedCache`（`data/xbrl_cache/failed.csv`、列は cik, accn, date）を追加。SEC が index.json
または実体ファイルで 404 を返した filing は `FetchOutcome::NotPublished`（通常のエラーや
「instance document 自体が無い」場合とは別の種類として区別）として検出し、今日の日付で記録する。
`xbrl::load` はキャッシュファイルの有無を見る前に、まず `FailedCache` にこの (cik, accn) が
30日以内に記録されていないかを見て、あれば `Fetcher` を一切呼ばずに `Loaded::SkippedKnownMissing`
を返す（`ingest` の出力では「skipped (known missing)」として別カウント）。30日を過ぎれば通常どおり
取得を試みる。一度でも取得に成功した filing は記録を消す（後でまた 404 になれば新しい30日の
猶予が始まる）。ユニットテストはすべて本物の SEC へは繋がず、(1) ローカルの TCP サーバーで 404 を
模して `Fetcher::fetch` が `NotPublished` を返すこと、(2) その `load()` が `FailedCache` に記録を
残すこと、(3) 一度記録されたものは `Fetcher` を渡さなくても（＝そもそも呼ばれないことが構造的に
保証される形で）30日以内はスキップされ、30日を過ぎると通常の経路に戻ること、(4) `save`/`load`
の CSV の往復、(5) 何も変わっていなければ `save` がディレクトリすら作らないこと、(6) 取得に
成功すれば記録が消えること、を確認（src/xbrl.rs のテスト16本、うち8本が新規）。
nightly.yml の `data/xbrl_cache` の cache ステップは行ごとではなくディレクトリ単位で保存するため、
`failed.csv` もコードの変更なしにそのまま同じキャッシュに乗る（コメントで明記した）。
R3（銀行の売上）も対応済み：`RevenuesNetOfInterestExpense` は revenue の優先順リストにすでに
入っているため、新しいコードは「優先順リストが（tag_map/manual も含めて）1件も解決できなかった
会社」にだけ発火する `facts::bank_revenue_fallback()`。GrossInvestmentIncomeOperating（BDC）を
最優先、無ければ InterestIncomeExpenseNet + NoninterestIncome を会計年度ごとに両方そろっている
ときだけ合算する。どちらの方法で出したかは facts_annual.source（`bank_net_revenue_sum` /
`bdc_gross_investment_income`）に残り、ingest の最後にも会社数を出す。JPM はこのフィクスチャでは
普通の revenue タグ（Revenues / RevenuesNetOfInterestExpense）をすでに持っているため、この
フォールバック自体は発火しない（regression確認のみ、loop.sh は変化なし）。tests/expected.csv の
JPM 2025 revenue 182,447,000,000 の行はまだ無い（保護ファイルのため私からは追加していない）。

人が確認したこと：
- TSM の 20-F は IASB 版の IFRS、決算発表は TIFRS。純利益と EPS は 20-F のほうが約1%低い。
  expected.csv の TSM の正解は 20-F の値で書く。
- AAPL の 2007〜2008 年の営業利益は、2010-01 の 10-K/A で修正された値が正しく使われている。
- XBRL のオンライン取得：SEC から取得・キャッシュ・SEC_USER_AGENT なしで止まる、の3つを TSM で確認（2026-12-27）。
- 方針（2026-12-27 決定）：継続事業の希薄化後 EPS（IncomeLossFromContinuingOperationsPerDilutedShare 等）は eps_diluted として認める。
- 方針（2026-12-27 決定）：LLM が選んだタグは人の承認なしでそのまま使う。間違いに気づいたら tag_map.csv を source=manual で直す。
- 方針（2026-12-27 決定）：revenue では LLM を使わない。優先順リストで決まらなければデータなし（NONE）。
  理由：使っていない100件で、LLM が選んだ revenue 6件のうち正しいのは多くて2件。特定の種類の収益を合計として選ぶ間違いが続いた。
- 方針（2026-12-27 決定）：total_assets でも LLM を使わない。優先順リスト（Assets）で決まらなければデータなし。
  理由：LLM に回るのは ETF・信託など総資産の考え方が違う会社がほとんどで、公正価値の開示額を総資産として選ぶ間違いがあった。
- 方針（2026-12-27 決定）：total_assets でも LLM を使わない。優先順リスト（Assets）で決まらなければデータなし。
  理由：LLM に回るのは ETF・信託など総資産の考え方が違う会社がほとんどで、公正価値の開示額を総資産として選ぶ間違いがあった。
- big_yoy の WARN 15件は、実際の業績の動き（税制改正、買収損失、金融危機など）。

## いま分かっている問題

- BDC の売上の代わりに使っている GrossInvestmentIncomeOperating に、先物で運用するファンド
  （例：CERES CLASSIC L.P.、SUPERFUND GREEN, L.P.）も入っている。売買の損益が本業なので、
  この数字は売上として意味がない。

## ループの進め方（TASKS.md があるとき）
- TASKS.md の [ ] の最初の1つだけを進める。完了条件を満たしたら [x] にしてコミットし、次へ進む。
- 「⏸人の確認待ち」の付いた作業は、コミットせずに差分を報告して止まる。
- 方針を決める必要があることに当たったら、TASKS.md の「決定待ち」に書いて止まる。
- 同じ作業で3回直しても完了条件を満たせなければ、分かったことを「メモ」に書いて止まる。
- 完了条件の文は書き換えない。テストを緩めて合格させない。
- Cloudflare、SEC、Nebius には接続しない。
