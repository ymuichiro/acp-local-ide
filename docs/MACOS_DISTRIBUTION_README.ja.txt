ACP Local IDE for macOS

この検証用リリースは試験用データで使用してください。
Apple シリコンの Mac、通常の Google Chrome、別途インストール・認証した
GitHub Copilot CLI が必要です。CLI は同梱・更新しません。

展開した .app をホームフォルダーの Applications に置きます。
ホームフォルダーに Applications がない場合は作成できます。
初回は次のコマンドをターミナルで実行し、パスワードを二度入力します。

launcher=@LAUNCHER@
data_dir="$HOME/Library/Application Support/acp-local-ide-desktop-preview"
"$launcher" auth --id admin --data-dir "$data_dir"
"$launcher" tls export-ca --data-dir "$data_dir" > "$HOME/acp-local-ide-ca.pem"

自分の Mac で書き出した公開 CA 証明書 acp-local-ide-ca.pem を Keychain Access に
読み込み、Chrome でローカル HTTPS を使えるよう信頼を設定します。
Finder でアプリを開き、Chrome で設定した ID とパスワードでログインします。
CLI が見つからない場合は、メニューバーから実行ファイルを選択できます。
CLI が Node.js を必要とする場合は別途用意してください。mise の既定の
グローバル Node.js は通常の検索先の後で探します。
終了はメニューバーの終了操作を使います。Chrome のタブを閉じても終了しません。

アプリのデータは ~/Library/Application Support/acp-local-ide-desktop-preview
に保存します。検証用候補と開発プレビューは同じ保存先を使います。
会話記録は画面左下のダウンロードアイコンから JSONL で書き出せます。
設定や CLI 側の会話データ・認証情報は含まれません。
この候補には保存データ全体のバックアップ・復元機能はありません。
会話記録の保管には JSONL 書き出しを使用してください。
GitHub の説明では CLI の既定の保存先は ~/.copilot で、COPILOT_HOME で
変更できます。会話を再開するには CLI 側のデータも必要になるため、CLI を
停止して別途保管してください。会話や認証情報などの機密を含む場合があります。
CLI 側の復旧方法は GitHub の案内を確認してください。再インデックスは
アカウントへの同期を伴います。このアプリは自動では行いません。
https://docs.github.com/en/copilot/how-tos/copilot-cli/use-copilot-cli/chronicle

更新前に、実行中の処理と未送信の入力を確認し、必要な会話記録を
JSONL に書き出してアプリを終了します。入手元とハッシュを確認してから
新しいアプリへ入れ替えます。更新後の保存形式を旧版が読めるとは限りません。
アプリを削除しても上記のデータは残ります。不要な場合は利用者自身で削除します。
別のバックアップ、旧 Node 版、CLI 側のデータはアプリから自動では削除しません。
