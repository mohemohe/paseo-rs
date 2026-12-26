# Paseo.rs

[English](README.md) | **日本語**

Paseo.rs は、多数のコーディングエージェントを並行して動かせる開発環境 [Paseo](https://github.com/getpaseo/paseo) を、ネイティブの Rust で再実装したプロジェクトです。daemon、CLI（`paseo-rs`）、デスクトップアプリ（`paseo-desktop`）で構成されており、UI の描画には Electron ではなく [Rune](https://github.com/anomalyco/rune) を使用しています。

> [!WARNING]
> **Paseo.rs は実験的（Experimental）なソフトウェアです。** 非公式のプロジェクトであり、本家 Paseo をそのまま置き換えるものではありません。大半の機能は実装済みですが、モックを用いた自動テストでしか検証していないものが多く、macOS 以外での動作確認もほとんど行っていません。不具合や破壊的変更が含まれる可能性があります。
>
> デフォルトでは本家 Paseo と同じホームディレクトリ（`~/.paseo`）を使用します。まずは[別のホームディレクトリ](#ソースからのビルド)で試し、大切なデータは事前にバックアップしてください。

## 対応状況

| プラットフォーム | 状況 |
| --- | --- |
| macOS 13 以降（Apple シリコン） | メインターゲットです。この環境で開発・テストを行っています。 |
| macOS 13 以降（Intel） | CI でビルドしています。実機での動作確認は行っていません。 |
| Linux x86_64、Windows x86_64 | CI でビルドしています。実機での動作確認はほとんど行っておらず、[未実装の機能](#未実装の機能)もあります。 |
| iOS、Android、Web | 対応予定はありません。本家 Paseo のクライアントをご利用ください。 |

通信プロトコルとホームディレクトリ内のファイル形式は、本家 Paseo に準拠しています。CLI とデスクトップアプリは本家の daemon にも接続でき、バージョン `0.20.3` との接続テストを行っています。

## 機能

### エージェント

- **組み込みプロバイダー:** Claude Code、Codex、GitHub Copilot、OpenCode、Pi、Oh My Pi（デフォルトではオフ）、Antigravity、Muse Code
- **その他のプロバイダー:** fx、goose、Hermes、Hoplite、カタログ掲載の ACP エージェント（Cursor、Gemini CLI、Mistral Vibe など）、任意のコマンド、プラグイン提供のプロバイダー
- モデル、effort、権限モード、プロバイダー固有設定の変更（実行中も可能）および、実行中エージェントのプロバイダー切り替え
- メッセージのキューイング、追加指示（steer）、中断、巻き戻し、フォーク、既存セッションのインポート、再起動後の再開
- 権限確認、質問、プラン、サブエージェント、使用量の表示
- エージェント向けツール（他エージェントの起動・メッセージ送信、ワークスペース・ターミナル・スケジュールの管理、ブラウザー操作）
- 同梱エージェントスキルの管理

### デスクトップアプリ

- プロジェクトおよびワークスペースのサイドバー（ステータス、ラベル、ピン留め、アーカイブと復元）、マルチウィンドウ、画面分割
- タイムライン（Markdown、Mermaid 図、数式、差分、検索、プロンプト一覧）
- 入力欄（ファイル添付、`@` メンション、スラッシュコマンド、Issue・PR 検索、下書き、エージェントプロファイル）
- ファイル一覧とエディター（シンタックスハイライト、検索・置換、オプションの Vim キーバインド）、画像・Markdown・HTML のプレビュー
- daemon の再起動後も維持される永続ターミナルと、エージェントが操作可能なブラウザータブ（macOS）
- コマンドセンター、カスタマイズ可能なショートカット、テーマ、英語・日本語の UI 対応
- アプリ内アップデート

### Git

- ワークスペースごとの worktree 管理と、`paseo.json` に定義したセットアップ・スクリプト・サービスの実行
- レビューコメントを付けられる差分表示、コミット、pull、push、マージ、stash
- プルリクエストのチェック、レビュー、ログの表示（GitHub、GitLab、Gitea に対応。対応範囲はプラットフォームごとに異なります）

### リモート接続と自動化

- TCP、Unix ソケット、Windows 名前付きパイプ、SSH、エンドツーエンド暗号化（E2EE）リレーによる接続
- 1 つのウィンドウでの複数ホスト表示と、ホストをまたいだエージェント連携
- パスワード、アカウント、デバイス鍵、招待、アクセス範囲の制限
- `cloudflared` または Tailscale Funnel によるサービスの公開
- スケジュールとハートビート、外部アプリ向け MCP サーバー、Paseo Hub

### プラグイン

- レジストリ、Git、npm、ローカルディレクトリからのインストール
- サーバー側: ライフサイクルフック、RPC、設定、プロバイダー、使用量の取得元、サインイン
- クライアント側: パネル、画面、サイドバー項目、コマンド、入力欄・タイムライン項目、テーマ

クライアント側のプラグインは [Boa](https://github.com/boa-dev/boa) 上で動作し、TypeScript と JSX は [Oxc](https://github.com/oxc-project/oxc) でトランスパイルします。サーバー側は別プロセスで動作し、Node.js の API を必要とするプラグインにはローカル環境の Node.js を使用します。本家に同梱されているプラグインは、すべてコンパイルでき、サーバー側を読み込めることをテストで確認しています。ただし、すべての画面が本家とまったく同じ見た目や動作になるとは限りません。

## 未実装の機能

**すべてのプラットフォーム**

- 音声機能（音声入力、音声モード、`speak` ツール）。設定の保存は可能ですが、動作には反映されません。実装予定もありません
- 本家 daemon が配信する Web UI および Docker イメージ
- リモートからの要求による daemon のアップデート
- Nightly アップデートチャネル（[#873](https://github.com/mohemohe/paseo-rs/issues/873)）
- 英語・日本語以外の表示言語
- Markdown の一部の細かな書式（h5 と h6 の書き分け、階層ごとの箇条書き記号、表の交互の背景色）（[#64](https://github.com/mohemohe/paseo-rs/issues/64)）

**Linux・Windows**

- ブラウザータブ内でのページ表示（アドレスバーのみ表示されます）。そのため、エージェントによるブラウザー操作も利用できません
- HTML ファイルのプレビューと、プラグインの `DocumentFrame`・`HtmlFrame`（[#958](https://github.com/mohemohe/paseo-rs/issues/958)）
- デスクトップ通知
- Windows のみ: daemon の再起動後も維持される永続ターミナル（[#896](https://github.com/mohemohe/paseo-rs/issues/896)）

**プラグイン**

- React および React Native との完全な互換性。よく使われるコンポーネントと hook は実装していますが、近い見た目や動作で代替しているものもあります
- プラグインが登録するトンネルプロバイダー
- 実行時に動的に組み立てたパスでの `import()`
- クライアント側 `Intl` の英語・日本語以外への対応、および `Intl.Segmenter`・`DisplayNames`・`DurationFormat`（[#958](https://github.com/mohemohe/paseo-rs/issues/958)）

## 実装済み・動作未確認の機能

実装は完了していますが、実環境での動作確認が済んでいない機能です。お試しいただいた際は、ぜひ [Issue](https://github.com/mohemohe/paseo-rs/issues) で結果を報告してください。

- **Linux・Windows の動作全般。** 特に、アプリ内アップデート、OS のファイル選択ダイアログ、Windows 名前付きパイプ、Windows でブラウザープロキシの接続元を特定する処理（[#873](https://github.com/mohemohe/paseo-rs/issues/873)）
- **macOS（Intel）向けビルド**
- **公開リリースからのアプリ内アップデート。** v0.1.0 にはアップデート機能がないため、公開リリースをこの方法で更新した実績はまだありません
- **実際のエージェントや外部サービスとの連携。** 自動テストでは、エージェントの CLI、GitHub、GitLab、Gitea、使用量 API、Paseo Hub、リレーサーバー、サービス公開、プッシュ通知をモックで代替しています。実際のサービスと連携してあらゆるケースで動作することは確認できていません
- **macOS における一部の操作。** ファイル選択パネルからの添付、Finder からのドラッグ＆ドロップ、システムのクリップボードからの貼り付け、および実際の Claude Code CLI を接続した画面全体の確認は、手動での検証が残っています（[#30](https://github.com/mohemohe/paseo-rs/issues/30)）
- **本家のモバイル・Web アプリから Paseo.rs の daemon への接続。** 相互接続テストは、本家の CLI および daemon との間でのみ行っています

## インストール

エージェントを使用するには、[Claude Code](https://docs.anthropic.com/en/docs/claude-code) や [Codex](https://github.com/openai/codex) など、利用するエージェントの CLI をあらかじめインストールしてサインインしておく必要があります。Node.js の API を使用するサーバー側プラグインには、`PATH` の通った `node` も必要です。

[リリースページ](https://github.com/mohemohe/paseo-rs/releases)からダウンロードしてください。

- **macOS:** `.dmg` を開き、`Paseo.rs.app` を Applications フォルダにドラッグします。署名および公証（Notarization）済みです。CLI は `Paseo.rs.app/Contents/MacOS/paseo-rs` に含まれています。
- **Linux・Windows:** アーカイブを展開し、`paseo-desktop` または `paseo-rs` を実行します（未署名）。同梱されている実行ファイルは同じフォルダ内に置いたままにしてください。

v0.1.0 はこの README に記載された内容よりかなり古く、macOS（Intel）向けビルドもありません。ここに記載されている機能を利用するには、ソースからビルドしてください。

## ソースからのビルド

Git と [rustup](https://rustup.rs/) が必要です。`rust-toolchain.toml` により Rust 1.99.1 が自動的に選択されます。Linux 環境では、[`release.yml`](.github/workflows/release.yml) の `build-linux` ジョブに記載された依存パッケージもインストールしてください。

```sh
git clone https://github.com/mohemohe/paseo-rs.git
cd paseo-rs
cargo build --workspace --locked
```

`~/.paseo` に影響を与えないよう、別のホームディレクトリを指定してデスクトップアプリを起動します。

```sh
export PASEO_HOME=/tmp/paseo-rs-demo
mkdir -p "$PASEO_HOME"
printf '%s\n' '{"version":1,"pluginsEnabled":true,"daemon":{"listen":"127.0.0.1:6768","relay":{"enabled":false}}}' > "$PASEO_HOME/config.json"
target/debug/paseo-desktop
```

アプリは指定したホームディレクトリの daemon を起動します（すでに起動している場合はそのまま接続します）。ポート 6768 を指定しているのは、デフォルトのポート 6767 を使用する本家 daemon との競合を避けるためです。リレーをオフにしているのは、本家と同様に `config.json` で明示的に無効化しないと有効になるためです。

デスクトップアプリを使わない場合は、daemon を直接起動します。

```sh
target/debug/paseo-rs daemon start
target/debug/paseo-rs workspace create . --isolation local
target/debug/paseo-rs run "Summarize this repository" --cwd .
target/debug/paseo-rs ls
target/debug/paseo-rs daemon stop
```

macOS では、`scripts/build_macos.sh` を実行することで `dist/macos/release/Paseo.rs.app` をビルドできます。

## ご利用前の注意点

- **プラグインはサンドボックスで隔離されません。** サーバー側のコードは、daemon を実行しているホスト上で、実行ユーザーと同じ権限で動作します。信頼できるプラグインのみをインストールしてください。
- **TCP による直接接続は暗号化されません。** daemon はループバックアドレスで待ち受け、リモート接続にはリレーまたは SSH を使用してください。
- **リレーがデフォルトで有効になる場合があります。** 既存の `config.json` にリレー設定がない場合、ペアリング済み端末からの接続を受け付けるため、daemon が `relay.paseo.sh` に接続します。無効にするには、`daemon.relay.enabled` を `false` に設定してください。
- **使用量の表示には認証情報を使用します。** daemon はキーチェーンや `~/.claude` から Claude Code の認証情報を、Pi の認証情報も所定の保存先から読み込み、トークンを Anthropic の API に送信します。無効にするには、`daemon.usage.enabled` を `false` に設定してください。
- **アプリはアップデートの有無を確認するため、`mohemohe.github.io` にアクセスします。** 設定からオフにできます。
- **worktree をアーカイブすると、`.env` など Git の管理対象外（無視設定）のファイルが削除されることがあります。** アーカイブを取り消しても、これらのファイルは復元されません。

## ドキュメント

いずれも英語で記載されています。

- [Usage](docs/usage.md): daemon、CLI コマンド、デスクトップアプリ、設定、エラーコード
- [Compatibility](docs/compatibility.md): プロトコル、プラグイン API、本家との違い
- [Architecture](docs/architecture.md): crate 構成、プロセス、データフロー
- [Development](docs/development.md): 検証手順、テスト、アプリのバンドル

## ライセンス

Apache-2.0 ライセンスです。[`LICENSE`](LICENSE) には本家 Paseo の著作権表示を引き継いでいます。`tests/fixtures/upstream` にあるプラグインのテストデータは本家から複製したもので、出典は [PROVENANCE.md](tests/fixtures/upstream/PROVENANCE.md) に記載しています。

サードパーティーのコードには、それぞれのライセンスが適用されます。主なものは Rune（MIT、`Copyright (c) 2026 Anomaly`）、Boa（Unlicense または MIT）、Oxc（MIT）です。Rune は特定の Git リビジョンに固定されており、一部の修正版 crate も同じリポジトリから取得しています（crates.io の `rune` パッケージとは無関係です）。アイコンは Lucide、[Dashboard Icons](https://github.com/homarr-labs/dashboard-icons)、本家 Paseo のものを使用しています。詳しくは [third-party notices](docs/third-party-notices.md) を参照してください。