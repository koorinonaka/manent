# マニュアルの図

root/t261115-903d が撮った。canvas「Manent Manual」の README の図の枠の一覧に 1 行ずつ対応する。
撮った機械は ALICE (1920x1080・100 % が 2 枚)。静止画は等倍で、拡大していない (2026-11-15 のユーザーの決定)。GIF は幅 960 に縮めた (切り抜きが 960 より狭いものは等倍)。
GIF ごとに、最初のフレームを `<名前>.poster.png` に置いた。alt は下書きで、root/t261114-e473 が本文に合わせて直す。

| ファイル | 章 | 節 | 種類 | 比 | 実寸 (px) | 容量 (バイト) | 注 | alt (日) | alt (英) |
|---|---|---|---|---|---|---|---|---|---|
| `start-install.png` | はじめに | インストール | 静止画 | 4:3 | 747x560 | 42364 | 手元で作った exe の写し (Manent-Setup-1.0.0.exe、Zone.Identifier の ZoneId=3) を開いた。「実行しない」で閉じた | SmartScreen の画面。「詳細情報」を押して、「実行」のボタンが出たところ | The SmartScreen dialog after clicking More info, with the Run anyway button showing |
| `start-first.gif` | ページの頭 | 大見出しの下 (本文は「はじめに > 最初の 1 枚」) | GIF | 16:9 | 960x540 | 346570 | 15 fps, 128 色; 入力モードの表示「A」を、消えた後のフレームの同じ所で覆った (1.10–1.73 秒) | PrintScreen を押して範囲をドラッグすると、その場にピンが出て、カーソルを載せるとツールバーが出る | Press PrintScreen, drag an area, a pin appears in place, and its toolbar shows on hover |
| `start-tray.png` | はじめに | トレイのアイコン | 静止画 | 4:3 | 400x300 | 24729 |  | トレイのメニュー。ピンが 2 枚あり、行の右にホットキーが見える | The tray menu with two pins and the hotkeys at the right of the rows |
| `capture-region.png` | 撮る | 範囲を選ぶ | 静止画 | 16:9 | 1440x810 | 28849 |  | 止めた画面の上で範囲をドラッグしているところ。暗幕と範囲の大きさのラベル | Dragging an area on the frozen screen, with the dimmed backdrop and the size label |
| `capture-ctrl.gif` | 撮る | Ctrl で窓や部品を選ぶ | GIF | 16:9 | 960x540 | 1044196 | 15 fps, 128 色; 入力モードの表示「A」を、消えた後のフレームの同じ所で覆った (1.03–1.70 秒); 撮影用の舞台のナビのボタンを、名前を付けたパネル (サイドメニュー) に入れて、ホイールの段 (ボタン → サイドメニュー → 窓全体 → サイドメニュー) を撮った | Ctrl を押すと、カーソルの下の部品が光る。クリックすると、その部品がピンになる | Holding Ctrl lights up the part under the cursor; a click pins that part |
| `capture-explorer.png` | 撮る | ほかの始め方 | 静止画 | 4:3 | 480x360 | 22522 | クラシックのメニュー (Win11 は「その他のオプションを確認」の先)。エクスプローラの左の欄は切り抜きの外 | エクスプローラで画像を右クリックし、「Manent でピン留め」を選ぶところ | Right-clicking an image in File Explorer and choosing Pin with Manent |
| `pins-opacity.gif` | ピン | 不透明度 | GIF | 16:9 | 960x540 | 502292 | 15 fps, 128 色 | ホイールでピンを拡大し、不透明度を下げて、下の画面と重ねる | Zooming a pin with the wheel, then lowering its opacity to see the screen beneath |
| `pins-toolbar.png` | ピン | ツールバー | 静止画 | 16:9 | 1440x810 | 43039 |  | ピンにカーソルを載せて、ツールバーとツールチップが出たところ | A pin with its toolbar and a tooltip shown on hover |
| `pins-clickthrough.png` | ピン | クリックを下の窓へ | 静止画 | 16:9 | 1440x810 | 30420 |  | クリックを下の窓へ通しているピンと、左上の印 | A pin passing clicks to the window below, with the mark at its top left |
| `pins-menu.png` | ピン | 右クリックのメニュー | 静止画 | 4:3 | 533x400 | 43414 |  | ピンの右クリックのメニュー。オンの行にチェックが付いている | The pin's right-click menu, with a check on the item that is on |
| `pins-reopen.png` | ピン | 閉じる | 静止画 | 4:3 | 480x360 | 34395 | 2026-12-15 実機 F23I39 3840x2160・倍率 150 %。debug ビルドを MCP 有効で起動し、MCP の capture でメニューの窓を撮り、annotate の rect で「閉じたピンを戻す」の行を囲み、save した。2/3 に縮め、角を丸く抜いて、ステージの色 (#DDE3EC) の 480x360 の中央に置いた | トレイのメニュー。ピンが 2 枚あり、その下の「閉じたピンを戻す」の行を赤い枠で囲んでいる | The tray menu with two pins, and the Reopen closed pin row below them boxed in red |
| `annotate-done.gif` | 書き込む | 完了とコピー | GIF | 16:9 | 960x540 | 291095 | 15 fps, 128 色 | 矢印と番号バッジとテキストを書き込み、「完了」でコピーする | Drawing an arrow, number badges and text, then copying with Done |
| `annotate-tools.png` | 書き込む | ツール | 静止画 | 16:9 | 1440x810 | 51438 |  | 注釈のツールバー。全部のツールと、色・線幅・文字の装飾のボタン | The annotation toolbar with every tool and the colour, width and text style buttons |
| `annotate-select.gif` | 書き込む | 選ぶ・動かす・消す | GIF | 16:9 | 960x540 | 146411 | 15 fps, 128 色 | 囲んで 2 つの注釈を選び、まとめて動かす | Selecting two annotations with a box and moving them together |
| `groups-group.gif` | ピンのグループ | グループにする | GIF | 16:9 | 960x540 | 753661 | 15 fps, 128 色 | Ctrl+クリックで 2 枚を選び、グループにして一緒に動かす | Ctrl+clicking two pins, grouping them and moving them together |
| `groups-close.png` | ピンのグループ | 閉じる | 静止画 | 16:9 | 1440x810 | 73396 |  | グループのピンを閉じるときの一覧。「このピンだけ閉じる」と「グループごと閉じる」 | The close list of a grouped pin: Close this pin only, or Close the group |
| `video-record.gif` | 動画と GIF ピン | 録画する | GIF | 16:9 | 960x540 | 1225944 | 15 fps, 128 色; 入力モードの表示「A」を、消えた後のフレームの同じ所で覆った (1.17–1.80 秒, 9.30–9.87 秒) | Shift+PrintScreen で範囲を選び、カウントダウンと録画の後に、GIF のピンが出て再生する | Shift+PrintScreen, select an area, count down and record, then a GIF pin appears and plays |
| `video-recording.png` | 動画と GIF ピン | 録画中 | 静止画 | 16:9 | 1440x810 | 33568 |  | 録画の枠と録画バー (残り時間) | The recording frame and the recording bar with the time left |
| `video-timeline.gif` | 動画と GIF ピン | タイムライン | GIF | 16:9 | 960x540 | 493027 | 15 fps, 128 色; 1.1.0 で撮り直した (帯のボタン) | 前後を切り詰め、フィルムストリップで範囲を選んで、フレームを消す | Trimming both ends, selecting a range on the film strip and deleting the frames |
| `video-options.png` | 動画と GIF ピン | 書き出し | 静止画 | 16:9 | 1680x945 | 154284 | 実機 F23I39 3840x2160・倍率 100 % (96 DPI)。原寸で切り抜き | 形式、サイズ上限、fps、倍率、品質を選び、予測サイズを見る書き出しのポップアップ | The export popup where you pick the format, size limit, fps, scale and quality and see the estimated size |
| `video-annotate.gif` | 動画と GIF ピン | GIF に書き込む | GIF | 16:9 | 960x540 | 229532 | 15 fps, 128 色 | 注釈モードで四角を描き、フィルムストリップで注釈の表示区間を選ぶ | Drawing a rectangle in annotation mode and choosing the frames it shows on |
| `save-band.png` | コピーと保存 | コピー・保存の帯 | 静止画 | 16:9 | 1440x810 | 30882 |  | コピーが終わったときに、画像の右上に出る帯 | The band at the top right of the image after a copy |
| `save-gifcopy.gif` | コピーと保存 | GIF のコピー | GIF | 16:9 | 960x540 | 224396 | 15 fps, 128 色; 書き出しが 400 ms を超えるよう、大きな GIF (1100x620・163 フレーム) をピンにしてコピーした。右クリックのメニューの「コピー」から | GIF をコピーすると、作成中の帯の後に完了の帯が出る | Copying a GIF: the progress band, then the done band |
| `settings-general.png` | 設定 | 一般 | 静止画 | 4:3 | 907x680 | 83530 | 1.1.0 で撮り直した (縦横比と Esc の行) | 設定の窓の「一般」 | The General section of the settings window |
| `update-check.png` | 更新 | 更新の確認 | 静止画 | 16:9 | 722x406 | 44772 | ODILE_UPDATE_URL で手元の JSON (v1.1.0) を返した | 設定の「更新」の行に、新しい版が出ているところ | The update row in the settings showing a new version |
