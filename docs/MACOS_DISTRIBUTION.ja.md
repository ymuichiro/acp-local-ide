# macOS 配布候補のビルド・署名・公証

Apple シリコン向けの配布候補を作ります。配布判断は [受け入れ状況](RELEASE_READINESS.ja.md) と [依存通知](LICENSE_AUDIT.ja.md) を確認してください。

## GitHub Actions

通常の配布 workflow は手動で起動します。通常の PR やブランチの push ではビルドしません。GitHub の既定ブランチに workflow を置いた後、Actions の **macOS distribution** を選びます。

1. 初回は既定ブランチ `main` を選び、`signed_draft` をオフにして実行します。Apple の資格情報を使わずに `macos-26` の ARM64 で `make verify` と下記の配布用ビルドが走り、未署名 ZIP と `SHA256SUMS.txt` が run の artifact に残ります。
2. 署名する場合は、テストと公開対象のレビューを終えた `main` 上のコミットに、`Cargo.toml` の版と一致する `vX.Y.Z` タグを作成します。対象タグを指定し、`signed_draft` をオンにして手動実行します。
3. `macos-signing` 環境で承認すると、同じ実行でビルドした候補に Developer ID 署名と公証を行います。チケットを添付した ZIP を展開し、署名チーム、版、チケット、Gatekeeper、ハッシュと実行環境のパスが入っていないことを検査します。
4. 署名用ジョブの成功後、別ジョブがタグのコミットと ZIP のハッシュを再確認し、`acp-local-ide-macos.zip` と `SHA256SUMS.txt` を含む GitHub Release の下書きを作ります。配布する ZIP を下書きからダウンロードして受け入れを完了し、承認後に Release を公開します。

### `main` 同期前に署名済み ZIP を検証する

非公開リポジトリで、審査済みの候補コミットだけを指す `macos-validation/vX.Y.Z` を、`Cargo.toml` の版と合わせて新規に1本 push します。タグが指すコミットの workflow が同じビルド・署名・公証・検証を実行します。`main` は更新せず、Release 下書きも作りません。同じ run の未署名・署名済み ZIP と各チェックサムを Actions から取得し、配布する ZIP の受け入れを完了します。受け入れた署名済み ZIP は同じバイト列で保管し、後日の手動 run で SHA-256 が変わった場合は、その ZIP で受け入れをやり直します。通常の公開用タグと手動の下書き作成は下記の環境で別に行います。

検証タグを送る前に、`macos-signing` のデプロイ対象を `v*` と `macos-validation/v*` のタグだけに限定します。タグ ruleset で両方の名前空間の作成を所有者または承認済みの専用の発行主体だけに許し、別の規則で例外なく更新・削除を禁止します。署名前の承認を設定できるプランでは必須レビューも設定します。GitHub Free の非公開リポジトリでは環境と環境シークレットを構成できません。GitHub Pro では非公開リポジトリに環境・対象タグの制限とタグ ruleset を設定できますが、非公開環境の必須レビューは使えません。適用されるタグ制限、発行権限、署名環境と利用枠を事前に確認できる場合に限り、検証タグを送ります。 [環境の設定](https://docs.github.com/en/actions/how-tos/deploy/configure-and-manage-deployments/manage-environments) · [タグの規則](https://docs.github.com/en/repositories/configuring-branches-and-merges-in-your-repository/managing-rulesets/available-rules-for-rulesets)

### 署名環境の設定

- リポジトリの環境 `macos-signing` を作成し、デプロイ可能な ref を許可したタグに限定します。プランが対応する場合は、署名者を承認できるレビュー担当を設定します。タグを作成できる主体も制限し、作成後の更新・削除を防ぐ ruleset を使います。タグのコミットと workflow を承認前に照合します。設定できる保護機能は GitHub のプランとリポジトリの可視性に依存します。[環境の設定](https://docs.github.com/en/actions/how-tos/deploy/configure-and-manage-deployments/manage-environments)
- 承認者は署名の前に、証明書の主体が公開できる組織名義であるか、その名義の公開を所有者が承認済みかを確認します。受領者は配布物から主体名とチーム ID を確認できます。個人情報なしの条件に合わない名義では署名ジョブを承認しません。
- 許可した Developer ID Application 証明書の 40 桁の SHA-1 フィンガープリントとチーム ID は、環境シークレット `APPLE_SIGNING_FINGERPRINT`、`APPLE_TEAM_ID` に設定します。旧設定で変数を使用した場合は同名の環境シークレットへ移行します。署名設定は `macos-signing` の環境だけに置きます。
- 環境シークレットに `APPLE_CERTIFICATE_P12_BASE64`、`APPLE_CERTIFICATE_PASSWORD`、`APPLE_NOTARY_KEY_P8_BASE64`、`APPLE_NOTARY_KEY_ID`、`APPLE_NOTARY_ISSUER_ID` を登録します。Developer ID Application 証明書と秘密鍵の PKCS#12、同じ用途に使う App Store Connect Team API キーを、許可された管理手段から登録します。Base64 の項目は各ファイルをエンコードします。署名用ジョブのインポート手順だけにシークレットを渡し、一時キーチェーンと鍵ファイルは実行内で削除します。[GitHub の証明書取り扱い](https://docs.github.com/en/actions/how-tos/deploy/deploy-to-third-party-platforms/sign-xcode-applications)
- 非公開リポジトリで実行する場合は、macOS runner の利用枠と上限停止を実行前に確認します。

### 失敗時の確認

- 公証がタイムアウトした場合、Apple では処理が続くことがあります。再実行前にチームの公証履歴から submission ID と結果を確認します。公証ログに issue がある場合、workflow は署名済み配布 ZIP の公開準備を止めます。
- Release 下書き作成が途中で失敗した場合、既にある下書きとアセットを確認します。下書きのタグ・コミット・ZIP のハッシュを照合し、確認済みのアセットを使って不足を修復します。
- Finder からの起動、Chrome・Copilot CLI での実作業、更新・異常終了後の保管データの復旧は、配布する同じ ZIP で確認します。workflow の検査範囲は署名済み ZIP の機械的な検証までです。

## ローカルで準備する

`scripts/macos_distribution.py` は、Cargo 通知の再生成と照合、Developer ID 署名、提出用 ZIP、受理済みの公証ログとの照合、チケット添付、署名・Gatekeeper の検査、配布 ZIP と SHA-256 の作成を扱います。Apple への提出は下記のコマンドで行います。

### 前提

- リポジトリのルートで候補ランチャーをビルドする。アイコンのコンパイルには Xcode 26 以降が必要。編集元は [AppIcon.icon](../assets/macos/AppIcon.icon)。候補は既存画面と同じ操作・SQLite 保存先・移行処理を使い、未検証の候補であることを画面に表示する。正式版ではなく、試験用データに限定する。
- macOS 27.2.1 上で Xcode 27.2 を使って作成したローカル候補の Mach-O では、`LC_BUILD_VERSION` の `minos` が `11.0` だった。`Info.plist` に `LSMinimumSystemVersion` の指定はない。実際の動作の確認範囲は [受け入れ状況](RELEASE_READINESS.ja.md) を参照する。最小 OS の値だけでは、旧版 macOS 上での起動や動作は確認できない。
- 候補の `Contents/Resources` に、アプリの `LICENSE`、Lucide の `LICENSE-LUCIDE`、出典を付けた `THIRD-PARTY-CARGO.txt` を含める。macOS の固定依存から通知を再生成し、包装・署名の前に同梱した内容と照合する。[配布前のライセンス確認](LICENSE_AUDIT.ja.md)
- Apple Developer ID Application 証明書と秘密鍵、Xcode の `notarytool`、キーチェーン内の公証用プロファイルを別途用意する。認証情報をコマンドやこのリポジトリに記録しない。
- 出力先はまだ存在しないディレクトリを指定する。入力の `.app` は変更しない。失敗時に残った出力は上書きせず、内容を確認してから新しい出力先を使う。

### 未署名の配布候補を作る

リポジトリのルートで実行します。Python 3.11 以降と `cargo-about` 0.9.2 を使います。既存の出力を上書きしないよう、実行ごとに macOS のユーザー一時領域に新しい出力先を作ります。

```sh
temporary="$(getconf DARWIN_USER_TEMP_DIR)"
distribution="$(mktemp -d "${temporary%/}/acp-distribution.XXXXXX")"
candidate="$distribution/candidate"
release="$distribution/signed"
cargo_about="$(command -v cargo-about)"

python3 scripts/macos_release_paths.py build \
  --output-directory "$candidate" --cargo-about "$cargo_about"
```

このコマンドは Actions と同じ手順でビルド時のワークスペース、Cargo、ホーム、一時領域のパスを一般化し、作成した未署名 ZIP の内容を検査します。同じチェックアウトと環境から既存の ZIP を再検査する場合は、`python3 scripts/macos_release_paths.py check "$candidate/acp-local-ide-macos-unsigned.zip"` を実行します。下の手順でも同じ出力先を使います。

### 配布実行ファイルの隔離起動

実行ファイルを直接呼ぶローカル検証では、macOS のユーザー一時領域に専用の保存先を作ります。同じ実行ファイルの通常起動ではアプリが Chrome を開きます。

```sh
temporary="$(getconf DARWIN_USER_TEMP_DIR)"
fixture="$(mktemp -d "${temporary%/}/acp-verify.XXXXXX")"
launcher="$candidate/ACP Local IDE.app/Contents/MacOS/acp-local-ide-app"
"$launcher" auth --id fixture --data-dir "$fixture/data"
"$launcher" tls export-ca --data-dir "$fixture/data" > "$fixture/ca.pem"
"$launcher" --data-dir "$fixture/data" --listen 127.0.0.1:0 --no-browser
```

`ACP local verification:` の後に表示する HTTPS URL と専用 CA を隔離ブラウザーで使い、設定したアカウントでログインします。終了は Ctrl+C または SIGTERM を使います。Finder 起動・Gatekeeper・ネイティブパネルの動作は、この起動とは別に確認します。

### 署名と提出用 ZIP

未署名候補には利用案内 `README.txt` と依存通知が含まれます。候補の動作、配布条件、公開できる署名名義を確認してからコピーに署名します。`APPROVED_IDENTITY` は承認済みの署名 ID に置き換えます。

```sh
python3 scripts/macos_distribution.py prepare \
  --app "$candidate/ACP Local IDE.app" \
  --identity 'APPROVED_IDENTITY' \
  --cargo-about "$cargo_about" \
  --output-directory "$release"
```

スクリプトは候補をコピーし、Hardened Runtime とタイムスタンプ付きで署名する。署名の検査に成功した場合、`notary-submission.zip` と照合用の状態ファイルを作成する。プレビューの bundle ID、部分通知、または再生成した通知と異なる候補は拒否する。

### 公証と仕上げ

Apple への送信は以下を明示的に実行する。終了後の submission ID を控える。通信切断などで結果が不明な場合は再送する前に `xcrun notarytool history --keychain-profile PROFILE` で確認する。

```sh
xcrun notarytool submit "$release/notary-submission.zip" \
  --keychain-profile PROFILE --wait

python3 scripts/macos_distribution.py finalize \
  --directory "$release" \
  --submission-id SUBMISSION_ID \
  --keychain-profile PROFILE
python3 scripts/macos_distribution.py verify \
  --directory "$release" \
  --version VERSION \
  --team-id TEAM_ID
```

仕上げは受理された公証ログの submission ID、ZIP の SHA-256、コードの CDHash を照合し、チケットを `.app` に添付して検証する。その後、署名と `spctl` を確認し、添付済みの `.app` から `acp-local-ide-macos.zip` と `SHA256SUMS.txt` を新規作成する。ログは ZIP に含めず `notary-log.json` に残す。複数 CPU 対応の全アーキテクチャーや、ダウンロードした成果物の Gatekeeper 表示はこの自動処理だけでは確認できない。

Apple の[公証手順](https://developer.apple.com/documentation/security/customizing-the-notarization-workflow)では、ZIP は公証に提出できるが、チケットは ZIP ではなく中のアプリに添付し、その後 ZIP を作り直す。署名・Hardened Runtime・タイムスタンプの条件は[Apple の説明](https://developer.apple.com/documentation/security/notarizing-macos-software-before-distribution)を参照する。
