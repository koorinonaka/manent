# 開発

Manent をソースからビルドする手順です。Windows 11 (x64) で動かします。

## 必要なもの

- Rust。版は `rust-toolchain.toml` で固定しています (1.97.1、`x86_64-pc-windows-msvc`)。
  `rustup` を入れておけば、初回のビルドで自動的に入ります。
- Visual Studio の C++ ビルドツール (MSVC のリンカ)。
- インストーラを作るときだけ [Inno Setup 6](https://jrsoftware.org/isinfo.php)。
  `winget install JRSoftware.InnoSetup` で入ります。

## ビルドと実行

```powershell
cargo build --release
.\target\release\manent.exe
```

実行ファイルは単体で動きます。起動するとトレイに常駐します。

## テスト

```powershell
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

## インストーラとポータブル zip

```powershell
pwsh scripts\New-Installer.ps1
```

リリースビルドをしてから、`publish\` に次の 2 つを作ります。

- `Manent-Setup-<版>.exe`: Inno Setup のインストーラ
- `Manent-<版>-portable.zip`: 単体の exe を入れた zip

ビルド済みの `target\release\manent.exe` から作るときは `-SkipBuild` を付けます。

## MCP サーバー

設定の「一般」で「AI エージェントから使う (MCP)」をオンにすると、起動中の Manent が
`http://127.0.0.1:47825/mcp` で MCP (Streamable HTTP、JSON の応答だけ) を受けます。
同じ PC からの接続だけを受けます。ポートは `%APPDATA%\Manent\settings.toml` の `mcp_port` で変えられます。

Claude Code には次のコマンドで登録します。

```powershell
claude mcp add --transport http manent http://127.0.0.1:47825/mcp
```

| ツール | 引数 | すること |
|---|---|---|
| `list_elements` | `window` (省略可) | 省くと、見えているウインドウの一覧 (hwnd・題・クラス・矩形)。`window` に hwnd を渡すと、そのウインドウの UI の部品 (ID・深さ・種類・名前・矩形)。最大 500 件・2 秒 |
| `capture` | `window` か `element` か `rect` のどれか 1 つ、`max_width` (省略可、既定 1280) | 撮って、撮った位置に静止画ピンを出す。ピンの ID と縮めた PNG を返す。手前に重なったウインドウは `overlapped_by` |
| `save` | `pin`、`name` (省略可) | `capture` のピンを、設定の保存先へ等倍の PNG で保存し、フルパスを返す。上書きはしない |
| `close_pin` | `pin` | `capture` のピンを閉じる |
| `annotate` | `pin`、`annotations` (1〜200 個)、`replace` (省略可)、`max_width` (省略可) | `capture` のピンに注釈を置き、注釈を焼き込んだ縮めた PNG を返す。1 回の呼び出しが「元に戻す」の 1 手。`replace: true` は先に注釈を全部外す。注釈モードのピンには置かない |
| `read_text` | `pin` | `capture` のピンの文字を Windows の OCR で読み取って返す (画面の行ごとに改行)。注釈を焼き込んだ絵を読むので、モザイクで隠した文字は出ない。文字が無ければ空。似た字・記号・アイコンは読み違えることがある |

`capture` の座標と矩形は、画面の物理ピクセルの `[x, y, 幅, 高さ]` です。
`annotate` の座標は、等倍のピンの画像のピクセルです (左上が原点。返す PNG の縮めたピクセルではない)。
触れるピンは `capture` で作ったものだけです。

`annotate` の注釈の `type` は、ツールバーの 9 種 (`arrow`・`line`・`rect`・`ellipse`・`text`・`badge`・`pen`・`highlighter`・`mosaic`) です。
`badge`・`rect`・`ellipse`・`mosaic` は、`list_elements` の部品の ID (`element`) でも置けます。
バッジは部品の左上の角に置きます (`anchor: "center"` なら中心)。
`ink`・`width`・`size`・`deco` はツールバーの表の値だけを受け、省くとツールバーの今の既定を使います。
バッジの `number` は、そのピンで次に振る番号以上だけを受けます。

### 番号付きスクショの Skill

`skills/manent-numbered-screenshot/` は、手順書やバグ報告の「番号付きスクショ」を作る Claude Code の Skill です。
流れは `list_elements` → `capture` → `annotate` → 結果を見て直す → `save` → `close_pin` です。
入れるには、このディレクトリを `~/.claude/skills/` へ写します。

```powershell
Copy-Item -Recurse skills\manent-numbered-screenshot "$HOME\.claude\skills\manent-numbered-screenshot"
```

## ライセンス

Manent は [MIT](../LICENSE) です。依存する crate (`base64`、`gif`、`lz4_flex`、`quantette`、`serde`、
`serde_json`、`toml`、`windows`、`windows-numerics`) は、すべて MIT または Apache-2.0 で使えます。

GIF の色の量子化には `quantette` を使います。よく使われる gifski (AGPL) と
imagequant (GPL) は、MIT で配る Manent とライセンスが合わないため使いません。
