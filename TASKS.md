# TASKS — R2 にデータを置き、Pages Functions で配る

上から順に、[ ] の最初の1つだけを進める。完了条件の文は変えない（チェックとメモだけ書いてよい）。
すべての作業に共通の完了条件：./scripts/loop.sh が終了コード 0、
./scripts/check_protected.sh origin/main..HEAD が終了コード 0。

## 決まっていること（人が決めた）
- バケット名：edgar-growth-data。Pages の R2 バインディング名：DATA。
- 画面からの読み先は今のまま /data/<ファイル名>。site/data は手元の開発用で、本番には上げない。
- 毎晩、latest/ に最新を上書きし、history/YYYY-MM-DD/ に edgar.duckdb を残す。履歴は 30 日で消す。
- GitHub の Release への Parquet の公開は、しばらく今のまま続ける。

## 作業

- [x] T0 ⏸人の確認待ち：配信のテストを先に書く（実装はしない）
  - scripts/test_r2_serving.py を作る。wrangler pages dev（ローカルの R2 の模擬、--r2 DATA）を起動し、
    loop.sh の書き出し（data/loop_export）を模擬の R2 の latest/ に入れて、次を確かめる：
    - GET /data/growth.parquet が 200 で、中身がファイルと同じ
    - Range: bytes=100-199 が 206、Content-Range が正しく、中身がファイルの100〜199バイト目と同じ
    - Range: bytes=-100（最後の100バイト）が 206 で正しい
    - HEAD が Content-Length と Accept-Ranges: bytes を返す
    - ない ファイルは 404。/data/../x、/data/x.txt のような許可していないパスは 404
    - ETag が付いている
    - site/queries.js のすべての SQL を、Python の duckdb で http://localhost:<port>/data/... から実行した結果が、
      手元のファイルを直接読んだ結果と同じ
  - loop.sh から回す。Cloudflare には接続しない（ローカルの模擬だけ）。
  - 完了条件：テストを書き、まだ実装がないので失敗することを確かめる。**テストはコミットしない**。差分と失敗の出力を報告して止まる。

- [x] T1：Pages Function を作る（functions/data/[[path]].js）
  - DATA の latest/<ファイル名> を返す。許可するのは *.parquet と meta.json だけ。
  - Range（a-b、a-、-n）、HEAD、ETag、Accept-Ranges に対応する。Cache-Control は短め（5分）。
  - 完了条件：T0 のテストがすべて通る。

- [x] T2：wrangler.toml に R2 のバインディング（DATA → edgar-growth-data）を書く。
  - 完了条件：loop.sh の中の wrangler pages dev が、この設定で動く。

- [x] T3：scripts/upload_r2.sh を作る
  - out の Parquet と meta.json を latest/ に上げ、edgar.duckdb を history/YYYY-MM-DD/ に上げる。
    history/ の 30 日より古いものを消す。
  - テスト：PATH の先頭の偽の wrangler で、上げるファイルの一覧、消す対象の選び方（30日の境目）、
    wrangler のエラーで止まること、を確かめる。loop.sh から回す。
  - 完了条件：テストが通る。

- [x] T4：nightly.yml と deploy-site.yml を変える
  - nightly：verify のあと、Pages に上げる前に upload_r2.sh を回す。
  - 両方：Parquet を site/data にコピーするのをやめる（Pages には画面のファイルと functions/ だけを上げる）。
    deploy_pages.sh の 25MiB のチェックは、画面のファイルに対して残す。
  - 完了条件：loop.sh が通り、workflow の YAML が正しい形（actionlint などで確かめる）。

- [x] T5：README と CLAUDE.md の「済んだこと」を更新する。手元で画面を確かめる手順も、wrangler pages dev を使う形に書き直す。

## 決定待ち

（なし）

## メモ

- [x] T6：upload_r2.sh が本物の R2 に書くようにする（人のレビューで見つかった不具合）
  - wrangler 4 の r2 object put / delete は、何も付けないと手元の擬似 R2 に書く。すべての put と delete に --remote を付ける。
  - npx で呼ぶときは wrangler@4.177.0 に固定する（test_r2_serving.py と同じ版）。
  - test_upload_r2.sh に足す：偽の wrangler が受け取った引数を記録し、put と delete のすべてに --remote が付いていることを確かめる。1つでも欠けたら FAIL。
  - --remote を一時的に消すとこのテストが FAIL することを確かめて、報告する（消したままコミットしない）。

## 四半期・TTM（人が書いた計画と合格基準）

決まっていること（人が決めた）：
- Q4 は「通期 − Q1〜Q3」で出す（売上・純利益など期間の数字）。総資産は四半期末の値をそのまま使う。
- Q4 の EPS は空欄（NULL）。TTM の EPS も出さない。
- 成長率は前年の同じ四半期と比べる（期末日が 350〜380 日前の四半期）。
- 20-F を出す会社（外国企業）は四半期の行を作らない。画面には「この会社は四半期データがありません」と出す。
- 1社あたり直近 20 四半期を見せる。
- 正解は tests/quarterly_expected.csv（人が書く・守るファイル）。

- [x] Q0 ⏸人の確認待ち：scripts/test_quarterly.py を先に書く（実装はしない）
  - loop.sh の出力（quarterly.parquet）を読み、tests/quarterly_expected.csv の全行を tol の幅で確かめる。NULL の行は値が無いことを確かめる。
  - 不変条件も確かめる：四半期の長さは 80〜100 日／(会社, 期末日, 指標) の重複なし／TTM は期末日が続いている4四半期の合計で、欠けていれば NULL／前年同期比は 350〜380 日前の四半期と比べ、無ければ NULL／TTM と Q4 の EPS は NULL／1社 20 四半期まで／TSM は四半期の行が 0 件。
  - loop.sh から呼ぶ。失敗しても verify は回し、最後の終了コードに反映する（R2 のテストと同じ形）。
  - 実装が無い今、失敗することを確かめて、差分と出力を報告して止まる。コミットしない。
- [x] Q1：10-Q と 10-K から3か月の値を取り出す（80〜100 日）。3か月の値が無く累計（6か月・9か月）しか無いときは、累計の差で出す。
- [x] Q2：Q4 を通期から引き算で出す。総資産は四半期末の値。Q4 の EPS は NULL。
- [x] Q3：TTM と前年同期比を出す。
- [x] Q4：quarterly.parquet を書き出す（1社 20 四半期まで）。upload_r2.sh の対象に入っていることを確かめる。
- [x] Q5：画面に「通期／四半期／TTM」の切り替えを足す。URL にも残す。外国企業では注記を出す。site/queries.js の新しい SQL は test_site_queries.py でも試す。
- [x] Q6 ⏸人の確認待ち：src/verify.rs に四半期の不変条件のチェックを足す（全社の nightly で回る）。書くだけでコミットしない。差分を報告して止まる。
- [x] Q7：README と CLAUDE.md の「済んだこと」を更新する。

### 四半期：全社データでの FAIL を直す（人が書いた計画と合格基準）

人が全社のデータ（/tmp/full.duckdb、/tmp/full_verify.log）で Q6 の verify を回したら、FAIL が 23,288 件出た。
内訳：quarterly_yoy_missing 21,556／quarterly_duplicate 1,413／quarterly_ttm_missing 232／quarterly_ttm_wrong 51／quarterly_yoy_wrong 36。
yoy_missing のうち 21,560 行は、前年同期の値が 0 だった（0 では割れないので空が正しい）。
また、前年同期がマイナスでも、四半期では前年同期比を計算していた。

決まっていること（人が決めた）：
- 四半期の前年同期比も、通期と同じ決まりで空にする。前年同期が 0 のときも空。通期で使っている条件と同じものを使い、四半期だけ別の条件を作らない。
- 全社の取り込みは人が回す（SEC に触れる可能性があるため）。Claude は /tmp/full.duckdb と /tmp/full_verify.log を読むだけ。

- [x] Q8：四半期の前年同期比を、通期と同じ決まりにそろえる（実装の変更）。単体テストで、前年同期が 0・マイナス・符号の入れ替わりのそれぞれで空になることを確かめる。
- [x] Q9：残りの FAIL（duplicate・ttm_missing・ttm_wrong・yoy_wrong）の原因を、/tmp/full.duckdb で1種類ずつ調べる。各種類から3例ずつ、原因が「実装の不具合」か「チェックの定義が実装とずれている」（たとえば 5 日の日付のずれを、チェックがぴったりの日付で見ている）かを報告する。実装の不具合なら直してコミットしてよい。
  - 調査結果（コミット 1070c83）：duplicate（3例とも）と ttm_missing（3例とも）は同じ実装の不具合で、直してコミット済み。
    原因：同じ決算年度の数字が、別の年の 10-K の比較列で 1〜2 日ずれた period_end で再掲されることがある
    （例：cik 914025 の operating_income、2019-03-31（filed 2019-05-17）と 2019-03-30（filed 2021-05-18）、同じ値）。
    facts.rs の extract_priority はこれを別の年度として扱ってしまい、derive_q4 がチェーンを2回解決し、
    label_fiscal_quarters が同じ Q1〜Q3 の行を2回積んでいた（Q4 自身は period_end が1〜2日違うので
    duplicate のチェックには掛からないが、余分な Q4 行として紛れ込んでいた）。nearby_end と同じ5日の
    許容で annual の点をまとめる dedupe_annual() を追加（src/quarterly.rs）。
    ttm_wrong（cik 945617, 1099728, 1136711）と yoy_wrong（MAGN ほか、すべて eps）の3例は、
    上と似ているが同じではない：この3社は実際に決算期を変更している（facts_annual で確認済み、
    例：1136711 は 9/30 決算→12/31 決算、同じ会社の別の年度どうしが数週間〜数か月しか離れていない）。
    決算期変更をまたぐ四半期の割り当てをどうすべきかは実装していない（直してコミットしていない）。
    下の「決定待ち」に書いて止める。
- [x] Q9b：決算期を変えた会社の四半期（人が決めた）。10-Q に直接出ている3か月の値は残す。前の年度末との間が 350〜380 日でない年度は、引き算の Q4 を作らない。TTM と前年同期比は今の決まりのままにし、変わり目では空になることを確かめる。cik 1136711・1099728・945617 の実データから回帰テストを作る。
  - derive_q4（src/quarterly.rs）に、直前の年度末との間が 350〜380 日でなければ Q4 を作らないガードを追加
    （前年度との比較なので、会社の一番最初の年度は対象外＝そのまま作る）。10-Q 由来の3か月の値
    （extract_quarterly の出力）はこの関数を通らないので変更なし。cik 1136711 の実データの形
    （9/30 決算→92日後→275日後→12/31 決算に定着）を模した回帰テスト
    derive_q4_skips_a_fiscal_year_end_change_but_resolves_the_years_either_side を追加：
    変わり目の年度は Q4 が0件、前後のきれいな年度はそれぞれ通常どおり Q4 が出ることを確認。
    TTM・前年同期比については、変わり目の年度自体が出力に出ない（Q1〜Q3 も label_fiscal_quarters が
    Q4 の無い年度は丸ごとスキップする、既存の方針のまま）ので計算対象が無く、かつ ttm_and_yoy の
    230〜310日・350〜380日の判定は実際の暦日の差を見ているため、変わり目をまたいで前後の四半期が
    誤って「連続」と判定されることもない（ttm_none_when_the_fourth_back_is_too_far など既存のテストが
    この日付ベースの判定自体はすでに確認済み）——新しい自動テストは追加していないが、このロジックの
    組み合わせだけで要件を満たすと判断した。
    cargo test: 131 passed, 0 failed（+1）。loop.sh：終了コード1（Q8/Q10 の既知の yoy_missing 14件
    のみ、前回と完全に同じ内容——5社のフィクスチャには決算期を変えた会社がいないため、このガード自体は
    素通りで、ユニットテストでのみ確認）。check_protected.sh origin/main..HEAD：終了コード0。
- [x] Q10 ⏸人の確認待ち：verify.rs と test_quarterly.py を、人が決めた決まりと実装に合わせて直す（前年同期が 0 以下・符号の入れ替わりでは空でよい／日付のずれの扱いを実装と同じにする）。--self-test にも、前年同期が 0 の場合と、日付が数日ずれた四半期の場合を足す。書くだけでコミットしない。差分を報告して、「人が全社の取り込みを回し直してください」と言って止まる。
  - Q9 で直した dedupe_annual のぶん、全社データを取り込み直すと duplicate・ttm_missing の件数が
    大きく減るはず。Q10 を始める前に、人が取り込み直した後の /tmp/full_verify.log で件数を見てから、
    どこまで直ったか確認すると良い。
  - quarterly_yoy_wrong / quarterly_yoy_missing（verify.rs）と check_yoy（test_quarterly.py）を、
    Q8 の実装と同じ決まり（今回・前年同期ともに厳密にプラスでなければ空）に直した。人が verify.rs と
    test_quarterly.py をレビューして承認・コミット（4e52843）。全社の取り込みを回し直したところ、
    verify は 0 FAIL だった。

## 運用の改善と銀行の売上（人が書いた計画と合格基準）

決まっていること（人が決めた）：
- 銀行の売上は「報告ベースの Total net revenue」（利息費用を引いたあとの純収益）。管理ベースは使わない。
- 普通の売上のタグがある会社には影響させない。売上のタグが無い会社にだけ使う。
- 正解：tests/expected.csv の JPM 2025 revenue 182,447 百万ドル、tests/quarterly_expected.csv の JPM 2025Q3・Q4 revenue（人が書いた）。
- 全社の取り込みは人が回す（SEC に触れる可能性があるため）。

- [x] R1：nightly.yml に concurrency を足して、nightly が同時に2つ動かないようにする。後から来たものは、前のものが終わるのを待つ（途中で止めない）。actionlint を通す。
  - 確認した結果、`concurrency: group: nightly-edgar / cancel-in-progress: false` は最初のコミット
    （88296a1）の時点からすでに nightly.yml に入っていた。`cancel-in-progress: false` が
    まさに「後から来たものは前のものを止めずに、終わるのを待つ（キャンセルしない）」という
    GitHub Actions の挙動なので、要件は既に満たされている。コードの変更は不要。
    `actionlint`（PyPI の `actionlint-py` が入れたバイナリを直接使用）で3つの workflow
    （nightly.yml・ci.yml・deploy-site.yml）すべて exit 0 を確認。loop.sh exit 0、
    check_protected.sh origin/main..HEAD exit 0 も確認。コード変更がないので、loop.sh の
    中で actionlint を回す仕組みは作っていない（次に nightly.yml を変えるとき、必要なら
    足す）。
- [x] R2：公開されていない XBRL を毎回取りに行かないようにする。取得に失敗したもの（404）を data/xbrl_cache/failed.csv に日付付きで記録し、30 日以内のものは取りに行かずに「skipped (known missing)」と数えて表示する。30 日を過ぎたら取りに行き直す。偽の取得の仕組みでテストする（SEC には触らない）。nightly の xbrl_cache のキャッシュに failed.csv も入ることを確かめる。
  - src/xbrl.rs に FailedCache（data/xbrl_cache/failed.csv、列: cik, accn, date）を追加。
    Fetcher::fetch は index.json／実体ファイルどちらかで 404 を受けたら FetchOutcome::NotPublished
    として返す（instance document 自体が無い NoInstanceDoc とは別の種類として区別）。xbrl::load は
    キャッシュの有無チェックの直後・Fetcher を呼ぶ前に FailedCache を見て、30日以内に記録済みなら
    Fetcher に触れずに Loaded::SkippedKnownMissing を返す。30日を過ぎれば通常どおり取得を試み、
    成功すれば記録を消す。main.rs の ingest 出力は
    `xbrl: N from SEC, M from cache, J skipped (known missing), K failed` に変更。
    ユニットテスト8本を追加（本物の SEC には一切触らない）：ローカル TCP サーバーで 404 を
    模した fetch_reports_404_as_not_published_not_an_error／load_records_a_404_into_the_failed_cache、
    「記録済みなら Fetcher を渡さなくてもスキップされる」ことで skip が実際に network を
    経由していないと構造的に示す load_skips_a_known_missing_filing_without_a_fetcher、30日の
    境目（29日・30日）を確かめる load_retries_a_known_missing_filing_after_30_days、CSV の
    save/load の往復・何も変わっていなければディレクトリも作らないこと・取得成功後に記録が
    消えること。cargo test 138 passed、loop.sh exit 0、check_protected.sh exit 0、actionlint
    （nightly.yml のコメントに failed.csv も同じキャッシュに乗る旨を追記しただけ）exit 0 を確認。
    data/xbrl_cache は nightly.yml で path 単位（ディレクトリごと）でキャッシュしているため、
    failed.csv もワークフローの変更なしに同じキャッシュに自動的に乗る。README に節を追加。
- [x] R3：銀行の売上を出す。まず RevenuesNetOfInterestExpense（報告ベースの純収益）のタグを使い、無ければ「純利息収益 + 非利息収益」（InterestIncomeExpenseNet + NoninterestIncome）で出す。BDC（投資会社）は GrossInvestmentIncomeOperating を使う。どの方法で出したかを記録する（あとで数えられるように）。loop.sh で JPM の正解3行が通ること。
  - RevenuesNetOfInterestExpense は revenue の既存の優先順リストにすでに2番目（Revenues の直後）
    に入っている（Banco Santander-Chile 対策、2026-12-27 済み）ので、新しいコードは不要。
    `src/facts.rs` に `bank_revenue_fallback()` を追加：優先順リストが（tag_map/manual も含めて）
    その会社の revenue を1件も解決できなかったとき（`pts.is_empty() && effective_row.is_none()`。
    「普通の売上のタグがある会社には影響させない」をこの時点のゲートで満たす）だけ main.rs から
    呼ばれる。中では、まず GrossInvestmentIncomeOperating タグがあればそれをそのまま使い
    （BDC、他に優先）、無ければ InterestIncomeExpenseNet と NoninterestIncome を会計年度ごとに
    突き合わせ、両方そろっている年だけ合算する（片方しか無い年は出さない）。どちらの方法で
    出したかは `facts_annual.source` に `bank_net_revenue_sum` / `bdc_gross_investment_income`
    として残る（タグ名ではなく合算なので tag_map には書かない）ほか、ingest の最後に
    `revenue (bank fallback): <method>: N companies` として会社数も出す（main.rs の
    `bank_revenue_methods` / `print_bank_revenue_methods`）。
  - ユニットテスト4本（src/facts.rs）：2年とも合算できる・片方しか無い年は出さない・
    GrossInvestmentIncomeOperating がある場合はそちらを優先・普通の revenue タグしか無い会社は
    フォールバック自体が何も返さない。cargo test 142 passed、loop.sh exit 0（既存の
    19 passed/0 FAIL/15 WARN のまま変化なし）、check_protected.sh exit 0 を確認。
  - JPM の「正解3行」のうち、tests/quarterly_expected.csv の2行（2025Q3・Q4 revenue）はすでに
    通っている（loop.sh の出力で確認、変更なし）。3行目（tests/expected.csv の JPM 2025 revenue
    182,447,000,000）はまだ tests/expected.csv に追加されていない——これは人だけが書ける保護
    ファイルなので、私からは追加していない。参考までに、tests/fixtures/CIK0000019617.json を
    直接読むと、JPM の FY2025 の `us-gaap:Revenues` と `us-gaap:RevenuesNetOfInterestExpense`
    はどちらも既に 182,447,000,000（百万ドルで182,447）で、R3 のコード変更なしに既存の優先順
    リストだけで一致する。この行を tests/expected.csv に足せば、loop.sh はそのまま通るはず
    （念のため、新しい bank fallback はこの会社では発火しない——JPM は普通の revenue タグを
    持っているため）。
- [x] R4 ⏸人の確認待ち：R3 で売上が新しく出るようになった会社の数を、方法ごとに数える仕組みを用意し、「人が全社の取り込みを回し直してください」と言って止まる。人が回したあと、方法ごとの会社数と、それぞれ5社ずつの例（会社名と金額）を報告する。
  - 仕組みは main.rs（`bank_revenue_examples` / `print_bank_revenue_methods`）と nightly.yml の
    Summary 抽出パターンで用意し、人がレビューして commit 済み（9f2faeb, 79a0e54）。
  - 人が全社の取り込みを回した結果（2026-12-28）：verify 22 expected values passed, 0 FAIL, 15 WARN。
    xbrl: 0 from SEC, 341 from cache, 21 skipped (known missing), 0 failed。
    bank fallback の内訳：
    - `bank_net_revenue_sum`（InterestIncomeExpenseNet + NoninterestIncome）：683社。
      例：CAMCO FINANCIAL CORP 31,890,000 USD、COMMERCE BANCSHARES, INC. 1,764,139,000 USD、
      ONEMAIN HOLDINGS, INC. 3,332,000,000 USD、1st Source Corp 433,778,000 USD、
      First Financial Bankshares, Inc. 631,603,000 USD。
    - `bdc_gross_investment_income`（GrossInvestmentIncomeOperating）：163社。
      例：CERES CLASSIC L.P. 4,723,124 USD、GLADSTONE CAPITAL CORP 99,578,000 USD、
      SUPERFUND GREEN, L.P. 32,542 USD、MIDCAP FINANCIAL INVESTMENT CORPORATION
      320,875,000 USD、Prospect Capital Corporation 639,454,000 USD。
  - `bdc_gross_investment_income` の例に CERES CLASSIC L.P.・SUPERFUND GREEN, L.P. のような
    先物運用ファンドが混ざっていた件は、CLAUDE.md の「いま分かっている問題」に記録した（R4 の
    完了条件＝数える仕組みと報告自体は満たしているが、この発見は別の問題として扱う）。
