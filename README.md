# ACP Local IDE

GitHub Copilot CLI にコードの調査や変更を依頼し、Git 差分を確認するためのローカル IDE です。macOS アプリを開くと、普段使っている Google Chrome に作業画面が開きます。

- 作業フォルダーを選び、チャットで `@` に続けてファイル名を入力し、候補から参照するファイルを選ぶ。画像も添付できる
- Copilot の確認質問に答え、ツールの許可や変更された差分を確認する
- 過去の会話へ戻り、会話記録を JSONL で書き出す

## macOS で使う

Apple シリコンの Mac、Google Chrome、別途インストール・認証した GitHub Copilot CLI が必要です。[Copilot CLI の導入手順](https://docs.github.com/en/copilot/how-tos/copilot-cli/set-up-copilot-cli/install-copilot-cli)

1. このリポジトリの **Releases** に掲載された macOS の ZIP を展開します。
2. **ACP Local IDE.app** をホームフォルダーの **Applications** に置きます。
3. 初回に[ローカルのログインと HTTPS を設定](docs/INSTALL_UPDATE_UNINSTALL.ja.md#macos-の初回設定)してから Finder で開きます。Chrome でログインし、作業フォルダーを選びます。

終了するときはアプリのメニューを使います。更新・削除、会話の保管や診断ログの手順は[利用ガイド](docs/INSTALL_UPDATE_UNINSTALL.ja.md)を参照してください。初版の受け入れ状況は[検証記録](docs/RELEASE_READINESS.ja.md)にあります。

## データの取り扱い

アプリは会話記録と設定を Mac に保存します。送信した入力や選択した資料はローカルの Copilot CLI へ渡り、認証先やモデルへの通信は CLI の設定に従います。[保存場所、送信と書き出しの詳細](docs/INSTALL_UPDATE_UNINSTALL.ja.md#データの取り扱い)

## 開発

macOS でソースから試すには Rust と Google Chrome を用意し、`make run` を実行します。初回設定とテストは[開発ガイド](docs/DEVELOPMENT_PREVIEW.ja.md)、署名と公証は[macOS 配布手順](docs/MACOS_DISTRIBUTION.ja.md)を参照してください。

アプリ本体は [MIT License](LICENSE) です。画面アイコンには [Lucide のライセンス](third_party/lucide/LICENSE)が適用され、依存ライブラリーの通知は配布物に同梱されます。
