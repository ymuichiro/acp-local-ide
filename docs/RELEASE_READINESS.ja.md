# macOS 初版の確認状況

初版候補は Apple シリコンの Mac 向けです。ローカルでは macOS 27.2.1、Chrome、GitHub Copilot CLI 1.0.119 を使用しました。Intel Mac、旧 macOS および Windows の実機動作は未確認です。[利用ガイド](INSTALL_UPDATE_UNINSTALL.ja.md)

## 固定した未署名 ZIP で確認済み

- Apple シリコン向けの ZIP を展開し、実行ファイルと同梱通知、ローカルアカウントの初期化と CA 証明書の書き出しを確認しました。
- 隔離した Chrome で GitHub Copilot CLI 1.0.119 と `gpt-6-luna` を使い、1回の60分間の連続試験で、3つの作業場所を各22往復、計66往復確認しました。
- 通常停止とアプリ強制終了時にエージェントの作業が止まり、同じ会話を再開できることを確認しました。停止を確認できない場合は、同じ保存先での再起動を保留します。

## 公開前の確認

GitHub Actions に署名・Apple 公証・Release 下書きの手順を用意しています。GitHub runner での実行、実署名、公証、下書き作成は未実施です。[macOS 配布手順](MACOS_DISTRIBUTION.ja.md)

配布する署名済みの最終 ZIP で Finder からの通常起動と Gatekeeper、日本語 IME、実 Copilot CLI での連続作業（20往復を3回、60分の連続利用）を確認します。更新時のデータ保全や復旧も、その候補の動作確認に含めます。確認した依存通知と残る公開条件は [配布前のライセンス確認](LICENSE_AUDIT.ja.md)に記載しています。
