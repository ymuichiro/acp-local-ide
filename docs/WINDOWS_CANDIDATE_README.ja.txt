acp-local-ide Windows 配布候補

これは未署名の検証用候補です。Windows 実機での起動、保存、終了、
GitHub Copilot CLI との接続は未検証です。正式な配布版ではありません。
重要なデータや実作業には使わず、試験用の作業場所を用意してください。

展開後、acp-local-ide-windows-app.exe を起動するとコンソールが開き、
インストール済みの Google Chrome にローカル画面を開こうとします。
Copilot CLI は同梱していません。別途インストール・認証してください。
通常終了はコンソールで Ctrl+C を押してください。閉じる操作でも停止を試みますが、
Windows が終了処理を中断する場合があります。管理者権限は前提にしません。

初期保存先は %LOCALAPPDATA%\acp-local-ide-development-preview です。
開発プレビューと同じ保存先を使うため、先に起動中の場合は停止してください。
--data-dir に別の絶対パスを指定すると、別の保存先を使えます。
標準の場所で CLI が見つからない場合は、起動時に実行ファイルを選択できます。
後から変更する場合は、アプリを終了して
同梱の choose-copilot-cli.cmd を実行してください。選択先は SQLite に保存します。
--agent C:\path\to\copilot.exe は、その起動だけで使う指定です。
保存済み会話の識別情報は、指定する実行ファイルの場所を変更しても保持します。
この選択画面とスクリプトは Windows 実機では未検証です。
対応する古い SQLite の保存先では、起動時の確認後にバックアップを作り、
保存形式を更新します。バックアップの保存場所を完了時に表示します。
この更新機能は Windows 実機では未検証です。

この候補には、保存データ全体のバックアップ・復元機能はありません。
必要な会話記録はアプリ画面から JSONL で書き出してください。設定や Copilot CLI 側の
会話・認証情報は JSONL に含まれません。Windows の ACL、SQLite、ダイアログ、
Chrome、ACP、終了の実際の動作は未検証です。

更新前にアプリを終了して必要な会話記録を JSONL で書き出し、入手元とハッシュを確認してから
入れ替えてください。更新後の保存形式を旧版が読めるとは限りません。
アプリを削除しても %LOCALAPPDATA%\acp-local-ide-development-preview のデータは
残ります。不要な場合は利用者自身で削除します。別のバックアップ、旧 Node 版、
CLI 側の会話・認証情報はアプリ側のバックアップや削除の対象外です。

LICENSE はアプリの MIT、LICENSE-LUCIDE は画面素材の通知です。
THIRD-PARTY-GCC-MINGW.txt と THIRD-PARTY-MINGW-W64.txt は
Windows x64 実行ファイルに静的リンクされた GCC・MinGW ランタイムの著作権・ライセンス通知です。
THIRD-PARTY-CARGO.txt は Rust 依存関係の通知一覧であり、配布全体の
ライセンス確認の完了を意味しません。
