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
（ここに、人が決めることを書いて止まる）

## メモ

- [x] T6：upload_r2.sh が本物の R2 に書くようにする（人のレビューで見つかった不具合）
  - wrangler 4 の r2 object put / delete は、何も付けないと手元の擬似 R2 に書く。すべての put と delete に --remote を付ける。
  - npx で呼ぶときは wrangler@4.177.0 に固定する（test_r2_serving.py と同じ版）。
  - test_upload_r2.sh に足す：偽の wrangler が受け取った引数を記録し、put と delete のすべてに --remote が付いていることを確かめる。1つでも欠けたら FAIL。
  - --remote を一時的に消すとこのテストが FAIL することを確かめて、報告する（消したままコミットしない）。
