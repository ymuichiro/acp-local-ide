# ACP Local IDE

Mac の作業フォルダーを開き、GitHub Copilot CLI にコードの調査や変更を依頼できるローカル IDE です。Chrome のチャットで `@` を入力してファイルを参照し、変更内容を Git 差分で確認できます。

<a id="installation"></a>

## インストール

Apple シリコン搭載の Mac、Google Chrome、[インストールと認証を済ませた GitHub Copilot CLI](https://docs.github.com/en/copilot/how-tos/copilot-cli/set-up-copilot-cli/install-copilot-cli) が必要です。

1. [Mac 版をダウンロード](https://github.com/ymuichiro/acp-local-ide/releases/latest/download/acp-local-ide-macos.zip)し、ZIP を展開します。
2. **ACP Local IDE.app** をホームフォルダーの **Applications** に置きます。
3. 初回だけターミナルで次のコマンドを実行し、[案内に従って設定](docs/INSTALL_UPDATE_UNINSTALL.ja.md#macos-の初回設定)します。

   ```sh
   "$HOME/Applications/ACP Local IDE.app/Contents/MacOS/acp-local-ide-app" setup
   ```

4. Finder でアプリを開き、Chrome でログインします。入力欄の下で作業フォルダーを選び、最初のメッセージを送ると会話が始まります。

会話と設定は Mac に保存されます。指示やファイルの内容は、CLI の設定やモデルに応じて外部へ送られる場合があります。

[利用ガイド](docs/INSTALL_UPDATE_UNINSTALL.ja.md) · [更新](docs/INSTALL_UPDATE_UNINSTALL.ja.md#更新と切り戻し) · [削除](docs/INSTALL_UPDATE_UNINSTALL.ja.md#削除) · [リリース一覧](https://github.com/ymuichiro/acp-local-ide/releases)

アプリ本体は [MIT License](LICENSE)、画面アイコンは [Lucide のライセンス](third_party/lucide/LICENSE) に従います。依存ライブラリーの通知は配布物に同梱しています。

共通操作のスタイルは [Notelligent UI 1.0.0 の元ソースと検算手順](public/vendor/notelligent-ui/README.md) を参照してください。
