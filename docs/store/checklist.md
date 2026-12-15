# Microsoft Store 提出のチェックリスト

ユーザーが上から順に行う。1 行 1 操作。Partner Center の画面の名前は 2026-11 時点の英語表記で書いた。名前が変わっていたら、近い項目を探す。

## A. 開発者アカウントを作る

1. https://storedeveloper.microsoft.com を開き、個人 (Individual) の開発者アカウントの登録を始める。
2. 登録に使う Microsoft アカウントでサインインする。
3. 発行者の表示名 (Publisher display name) を入れる。ストアに作者名として出る。
4. 本人確認の手順を終える。登録料を求められたら、払うかどうかをその場で決める。
5. 登録の完了のメールを待ち、Partner Center (https://partner.microsoft.com/dashboard) にサインインできることを確かめる。

## B. 名前を予約する

1. Partner Center で「Apps and games」を開く。
2. 「New product」から「MSIX or PWA app」を選ぶ。
3. 名前に `Manent` を入れ、「Check availability」を押す。
4. 使えると出たら「Reserve product name」を押す。使えないと出たら、ここで止めて別の名前を決める。

## C. Identity の値を取ってリポジトリに書く

1. 予約した製品の「Product management」から「Product identity」を開く。
2. `Package/Identity/Name` の値を写す。
3. `Package/Identity/Publisher` の値 (`CN=` で始まる) を写す。
4. `Package/Properties/PublisherDisplayName` の値を写す。
5. 3 つの値を、root/t261110-4d52 が作る `packaging/` の設定ファイルの該当する項目に書く。
6. root/t261110-4d52 の手順でパッケージを作り直し、`.msixupload` を用意する。

## D. 提出の中身を入れる

1. 製品の「Start your submission」を押す。
2. 「Pricing and availability」で価格を「Free」にする。
3. 同じ画面で、公開する市場を選ぶ (既定はすべての市場)。
4. 「Properties」でカテゴリを選ぶ (案: Productivity、またはUtilities & tools)。
5. 同じ画面のプライバシーポリシーの URL に `https://koorinonaka.github.io/manent/privacy.html` を入れる。
6. 同じ画面の Web サイトに `https://koorinonaka.github.io/manent/` を、サポートの連絡先に `https://github.com/koorinonaka/manent/issues` を入れる。
7. 「Age ratings」で質問票 (IARC) に答える。Manent は利用者どうしのやり取り、購入、位置情報、暴力や性的な内容を持たない。
8. 「Packages」に `.msixupload` を上げ、対象の端末を Desktop だけにする。
9. パッケージが `runFullTrust` を宣言しているなら、「Submission options」の制限付きの機能の説明に「Win32 のデスクトップアプリで、画面のキャプチャとトレイへの常駐に要る」と書く。
10. 「Submission options」の説明に `unvirtualizedResources` の理由の文が残っていたら消す。この capability は 2026-11-20 の認定で却下され、パッケージから外した。
11. 「Store listings」で日本語 (ja-jp) を追加し、`docs/store/listing.ja.md` の各節を同じ名前の欄に貼る。
12. 「Store listings」で英語 (en-us) を追加し、`docs/store/listing.en.md` の各節を同じ名前の欄に貼る。
13. 各言語にスクリーンショットを上げる。画像は `docs/store/screenshots/<言語>/` にあり、順番は掲載情報の原稿の「スクリーンショット」の節にある。

## E. 提出する

1. 提出の概要の画面で、すべての項目が「Complete」になっていることを確かめる。
2. 「Submit to the Store」を押す。
3. 審査の結果のメールを待つ。不合格なら、メールにある理由をリポジトリのタスクに起こす。

## F. 新しい版を出す (2 回目からの提出)
タグを push すると、Release の workflow が通った後に `.github/workflows/store.yml` が `manent-msix` の `.msixupload` を Store へ出し、審査に回す。
「この版の新機能」には、`docs/store/listing.ja.md` と `listing.en.md` の「この版の新機能」の節から、`<版>: ` で始まる行が入る。日本語の掲載情報には日本語の行、ほかの言語には英語の行が入る。その版の行が無いと、workflow は止まる。
次の値が secrets に無いと、workflow は警告を出して何も出さない。最初に 1 回だけ用意する。
1. Partner Center の「Account settings」から「Tenants」を開き、開発者アカウントに Microsoft Entra のテナントが関連付いていることを確かめる。無ければ、同じ画面で作るか関連付ける。
2. Microsoft Entra 管理センター (https://entra.microsoft.com) の「App registrations」で、アプリを 1 つ登録する。Liveback で登録したアプリがあれば、それを使い回せる。
3. 登録したアプリの「Certificates & secrets」でクライアント シークレットを作り、値を控える。値は作った直後にしか表示されない。
4. Partner Center の「Account settings」から「User management」の「Microsoft Entra applications」を開き、2 のアプリを追加して「Manager」の役割を付ける。役割が無いと、workflow は「Check for a submission in certification」の段で `401` (`Identity cannot be authorized`) を受けて止まる。
5. GitHub のこのリポジトリの「Settings」から「Secrets and variables」の「Actions」を開き、次の 4 つを登録する。
   - `STORE_TENANT_ID`: Entra の「Overview」の Tenant ID
   - `STORE_SELLER_ID`: Partner Center の「Account settings」にある Seller ID
   - `STORE_CLIENT_ID`: 2 のアプリの Application (client) ID
   - `STORE_CLIENT_SECRET`: 3 で控えた値
6. 前のタグを出し直すときは、Actions の「Store」を「Run workflow」で実行し、`run_id` にそのタグの Release の実行番号を入れる。`manent-msix` は 7 日で消え、後の Release が走っても消える。出し直せるのは、その間だけ。
7. 手動の実行は既定 (`draft_only` にチェック) では、API で下書きを作るところで止まる。この下書きはコミット前なので、Partner Center の画面には出ない。画面には前の版の内容が出る。中身は実行ログの「Set the release notes」の段にある JSON で確かめる。Partner Center では下書きを編集せず、「Submit for certification」も押さない。確かめたら、`draft_only` のチェックを外して同じ `run_id` で実行し直す。この実行が下書きを作り直し、審査に回す。

workflow は次の場合に Store を変えずに止まる。
- 審査中の提出がある。審査の結果を待ってから、6 の手順で出し直す。この場合の振る舞いはまだ実測していない。
- Partner Center で作った下書きがある。API はこの下書きを消せない。Partner Center で提出か削除をしてから、6 の手順で出し直す。

API で作った下書き (前の `draft_only` の実行で作ったもの) は、次の実行が消して作り直す。

掲載情報の説明やスクリーンショットを変えるときは、Partner Center の「Store listings」で直す。workflow は新機能の欄のほかは、前の提出のまま出す。

## 提出の前に済ませること

- `site/privacy.html` が gh-pages に出ていて、上の URL で開けること。
- ストア版が更新の確認をしないこと (root/t261110-0a7e)。プライバシーポリシーは、ストア版は通信しないと書いている。
