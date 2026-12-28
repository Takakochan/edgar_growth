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

- 決算期を変更した会社（例：cik 1136711 は 9/30 決算→12/31 決算、1099728 は 12/31→6/30、945617 も
  6/30→12/31 のあと空白期間をはさんで再開）で、四半期（Q1〜Q4）の割り当てをどうするか。
  /tmp/full.duckdb の quarterly_ttm_wrong 3例・quarterly_yoy_wrong 3例（TASKS.md Q9 の調査）は、
  いずれもこの3社に集中していて、決算期の変更の前後で重なる annual の点（通常の年度末どうしが
  数週間〜数か月しか離れていない、人が作った決算の移行期間）が、dedupe_annual（近い annual の点を
  1〜2日の誤差でまとめる、Q9 で直した不具合）では同じものとして扱えない距離にある。
  このまま何もしないと、この3社は四半期データが不正確（重複・ずれ）になる。
  考えられる選択肢（決めていない）：
  1. 決算期変更をまたぐ期間は四半期を作らない（annual の点の間隔が、通常の四半期チェーンの
     根拠にできないくらい近い・短いときは、その年度をまるごとスキップする）。
  2. 変更前後の決算期をそれぞれ独立に扱い、重なる期間がある場合は新しい決算期を優先する
     （古い決算期側のその期間は無視する）。
  3. 他の方法。
  どれを選ぶか、または優先度を下げて後回しにするかを教えてください。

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
- [ ] Q6 ⏸人の確認待ち：src/verify.rs に四半期の不変条件のチェックを足す（全社の nightly で回る）。書くだけでコミットしない。差分を報告して止まる。
- [ ] Q7：README と CLAUDE.md の「済んだこと」を更新する。

## 四半期：全社データでの FAIL を直す（人が書いた計画と合格基準）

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
- [ ] Q10 ⏸人の確認待ち：verify.rs と test_quarterly.py を、人が決めた決まりと実装に合わせて直す（前年同期が 0 以下・符号の入れ替わりでは空でよい／日付のずれの扱いを実装と同じにする）。--self-test にも、前年同期が 0 の場合と、日付が数日ずれた四半期の場合を足す。書くだけでコミットしない。差分を報告して、「人が全社の取り込みを回し直してください」と言って止まる。
  - Q9 で直した dedupe_annual のぶん、全社データを取り込み直すと duplicate・ttm_missing の件数が
    大きく減るはず。Q10 を始める前に、人が取り込み直した後の /tmp/full_verify.log で件数を見てから、
    どこまで直ったか確認すると良い。
