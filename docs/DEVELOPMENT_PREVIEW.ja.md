# ソースからの起動と検証

macOS での開発にはリポジトリが指定する Rust、Google Chrome、別途インストール・認証した GitHub Copilot CLI を用意します。アプリの利用と保存データは[利用ガイド](INSTALL_UPDATE_UNINSTALL.ja.md)を参照してください。

## HTTPS とログインの初期設定

ソースからの初回起動前にローカルのログインと HTTPS を準備します。`make run` と `make dev` は `~/Library/Application Support/acp-local-ide/` を使います。

```sh
make generate-user
make export-ca > acp-local-ide-ca.pem
make run
```

`make generate-user` は `admin` のパスワードをターミナルで二度求めます。自分の Mac で書き出した公開 CA 証明書を Keychain Access に読み込み、TLS の信頼を設定します。Finder 用の `.app` を使う場合は、展開した ZIP の README にあるランチャーで同じ初期化を行います。初期化と起動の保存先をそろえてください。[導入手順](INSTALL_UPDATE_UNINSTALL.ja.md#macos-の初回設定)

Chrome では通常 `https://127.0.0.1:4317/` のログイン画面が開きます。終了はアプリのメニューから行います。

## macOS アプリ形式の開発プレビュー

Xcode 26 以降と Python 3.11 以降を用意します。`target/` を出力先にする場合の例です。

```sh
make build CARGO_TARGET_DIR=target
python3 scripts/build_macos_preview.py \
  --binary target/release/acp-local-ide-preview-app \
  --output target/acp-local-ide-desktop-preview.app
python3 scripts/package_macos_preview.py \
  --bundle target/acp-local-ide-desktop-preview.app \
  --output target/acp-local-ide-desktop-preview.zip
```

この ZIP は未署名の開発プレビューで、`Contents/Resources/THIRD-PARTY-CARGO.txt` に Cargo 依存の通知を収録します。既定の保存先は `~/Library/Application Support/acp-local-ide-desktop-preview` です。試験用の保存先を使います。Copilot CLI は `~/.local/bin` や Homebrew の標準パスなどから探します。自動検出できない場合は、アプリのメニューから信頼する CLI の実行ファイルを選べます。Node.js が必要な CLI には Finder から利用できる実行環境を用意します。[macOS 配布候補の作成と署名](MACOS_DISTRIBUTION.ja.md)

## 開発時の自動検証

`rust-toolchain.toml` の Rust と、Node.js 22.12.0 以降、Python 3.11 以降、uv、`package.json` の pnpm を用意します。テストで `python3` を呼び出すので、対応版を `PATH` で選びます。

```sh
pnpm install --frozen-lockfile
uv sync --locked
make verify
```

個別の入口は `make help` で確認できます。`make verify` は通常テストを実行します。実 Copilot CLI、Chrome の画面操作や配布候補固有の検証は[初版の確認状況](RELEASE_READINESS.ja.md)を参照してください。

### ロック状態の読み取り専用確認

保存先が開かない場合は、アプリの終了処理を待ち、対象のマーカー付き保存先を絶対パスで指定して状態を確認します。アプリ内の実行ファイルに `--inspect-lock` と保存先を渡す方法もあります。

```sh
cargo run --locked --bin acp-local-ide-dev -- \
  --experimental --data-dir /absolute/path/to/marked-preview --inspect-lock
```

PID が見つからない場合も、その結果だけでロックの手動削除を判断しないでください。対応する形式と停止・ソケット・移行の条件をすべて確認できる場合は、起動時に自動復旧を試みます。個別の復旧コマンドは macOS ランチャーの `--help` にあります。

## モデルに接続しない画面確認

試験専用の新しい保存先と合成 ACP を使って、モデル接続を行わずに画面を確認できます。

```sh
cargo run --locked --bin acp-local-ide-dev -- \
  --experimental --development-ui \
  --data-dir "$HOME/Library/Application Support/acp-local-ide-test-preview" \
  --agent node --agent-arg "$PWD/test/fake-copilot.mjs"
```

この保存先で作成したログインと公開 CA を使います。Windows のソースと包装処理は開発プレビュー用で、動作確認の範囲は[利用ガイド](INSTALL_UPDATE_UNINSTALL.ja.md)を参照してください。
