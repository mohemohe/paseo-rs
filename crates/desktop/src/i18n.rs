//! Desktop display language. Japanese source strings double as fallback text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lang {
    En,
    Ja,
}

pub fn resolve(preference: &str) -> Lang {
    match preference {
        "en" => Lang::En,
        "ja" => Lang::Ja,
        // Rune publishes the current run before rendering, including snapshots
        // started with App::args rather than process arguments.
        _ if cfg!(test) || rune::tooling::headless_run().is_some() => Lang::Ja,
        _ => system_language(),
    }
}

#[cfg(target_os = "macos")]
fn system_language() -> Lang {
    use objc2_foundation::NSLocale;
    if NSLocale::preferredLanguages()
        .firstObject()
        .is_some_and(|s| s.to_string().starts_with("ja"))
    {
        Lang::Ja
    } else {
        Lang::En
    }
}

#[cfg(not(target_os = "macos"))]
fn system_language() -> Lang {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|key| std::env::var(key).ok().filter(|v| !v.is_empty()));
    if locale.is_some_and(|s| s.starts_with("ja")) {
        Lang::Ja
    } else {
        Lang::En
    }
}

pub fn tr(lang: Lang, ja: &'static str) -> &'static str {
    if lang == Lang::En
        && let Ok(i) = EN.binary_search_by_key(&ja, |&(key, _)| key)
    {
        return EN[i].1;
    }
    ja
}

/// Substitute only placeholders in the template, leaving argument text untouched.
pub fn trf(lang: Lang, ja: &'static str, args: &[&str]) -> String {
    let mut rest = tr(lang, ja);
    let mut out = String::with_capacity(rest.len());
    while let Some((prefix, after)) = rest.split_once('{') {
        out.push_str(prefix);
        if let Some((index, tail)) = after.split_once('}')
            && let Ok(i) = index.parse::<usize>()
            && let Some(arg) = args.get(i)
        {
            out.push_str(arg);
            rest = tail;
        } else {
            out.push('{');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

#[rustfmt::skip]
static EN: &[(&str, &str)] = &[
    ("**価格の表示**を更新しました。金額は小数点以下 2 桁で表示されます。", "Updated **price formatting**. Amounts now display two decimal places."),
    ("Command/Ctrl+Enterでキューに追加。", " Command/Ctrl+Enter queues."),
    ("Command/Ctrl+Enterで送信。", " Command/Ctrl+Enter sends."),
    ("Enterで改行します。", " Enter inserts a new line."),
    ("Paseo はこのコンピューターにインストール済みのエージェント CLI を使います", "Paseo runs the agent CLIs already on this computer"),
    ("Paseo へようこそ", "Welcome to Paseo"),
    ("{0} の詳細", "Details for {0}"),
    ("{0} を再読み込み", "Reload {0}"),
    ("{0} を再読み込みしました", "Reloaded {0}"),
    ("{0} を有効にしました", "Enabled {0}"),
    ("{0} を有効化", "Enable {0}"),
    ("{0} を無効にしました", "Disabled {0}"),
    ("{0} を無効化", "Disable {0}"),
    ("{0}に失敗しました: {1}", "{0} failed: {1}"),
    ("{0}に失敗しました: {1}: {2}", "{0} failed: {1}: {2}"),
    ("{0}を{1}", "{1}: {0}"),
    ("{0}テーマで表示します", "Use the {0} theme"),
    ("{0}（モック）", "{0} (mock)"),
    ("、", ", "),
    ("このデバイス", "This device"),
    ("このデバイスで許可され、ホストと個別の設定がともに有効なときに起動します", "The runtime starts when this device allows the plugin and both the host and plugin settings are enabled"),
    ("このホストはオフラインです", "This host is offline"),
    ("すべて", "Full"),
    ("なし", "None"),
    ("まずは外観を選びましょう", "Let's start by picking a look"),
    ("ようこそガイドをもう一度開く", "Run the welcome guide again"),
    ("アプリの言語", "App language"),
    ("アプリバージョン", "App version"),
    ("アプリ情報", "About"),
    ("イベント", "Events"),
    ("インストール先", "Install location"),
    ("インストール済み", "Installed"),
    ("インストール済みプラグイン", "Installed plugins"),
    ("インストール済みプラグインとギャラリー", "Installed plugins and gallery"),
    ("インストール済みプラグインによる通知の送信を許可します", "Allow installed plugins to send notifications"),
    ("インターフェースサイズ", "Interface size"),
    ("エラー", "Error"),
    ("エージェントがエラーで停止したとき", "When an agent stops with an error"),
    ("エージェントがターンを完了したとき", "When an agent completes a turn"),
    ("エージェントが完了", "Agent finished"),
    ("エージェントが権限を要求", "Agent needs permission"),
    ("エージェントにどこで作業させますか", "Where should your agents work?"),
    ("エージェントのエラー", "Agent errored"),
    ("エージェントを中断", "Interrupt agent"),
    ("エージェント入力", "Agent Input"),
    ("エージェント実行中、{0}でキューに追加します。{1}", "When the agent is running, {0} queues the message.{1}"),
    ("エージェント実行中、{0}で中断します。{1}", "When the agent is running, {0} interrupts it.{1}"),
    ("エージェント実行中、{0}で現在のターンに指示を送ります。{1}", "When the agent is running, {0} steers the active turn.{1}"),
    ("キュー", "Queue"),
    ("キュー非対応のホストでは現在のターンに指示を送ります。", "On hosts without queue support, messages steer the active turn."),
    ("クライアントランタイム", "Client runtime"),
    ("クライアントランタイムは起動していません", "Client runtime is not running"),
    ("グループ化", "Group by"),
    ("コマンドセンターを切り替え", "Toggle command center"),
    ("コミュニティ", "Community"),
    ("コンテンツとコードのプレビュー", "Readable content and code preview"),
    ("コンテンツサイズ", "Content size"),
    ("コンテンツ幅", "Content width"),
    ("コード、差分、ターミナル出力で使用されます。システムデフォルトにするには空のままにしてください", "Used in code, diffs, and the terminal output. Leave empty for the system default"),
    ("コード、差分、ターミナル出力に使用されます", "Used for code, diffs, and terminal output"),
    ("コードサイズ", "Code size"),
    ("コードフォント", "Code font"),
    ("コードフォントファミリー", "Code font family"),
    ("コード用の色、アプリのテーマとは独立しています", "Colors for code, independent of the app theme"),
    ("サイドバー", "Sidebar"),
    ("サイドバーの幅", "Sidebar width"),
    ("サイドバーの幅をリセット", "Reset sidebar width"),
    ("システム", "System"),
    ("システムの外観に従います（現在: {0}）", "Follow system appearance (currently {0})"),
    ("システムデフォルト", "System default"),
    ("ショートカット", "Shortcuts"),
    ("ステータス", "Status"),
    ("ステータス変更", "Status change"),
    ("セットアップ", "Setup"),
    ("セットアップをスキップ", "Skip setup"),
    ("ソース", "Source"),
    ("タブを上に移動", "Move tab up"),
    ("タブを下に移動", "Move tab down"),
    ("タブを右に移動", "Move tab right"),
    ("タブを左に移動", "Move tab left"),
    ("タブバーの「+」から開きます", "Open from “+” in the tab bar"),
    ("タブ＆ペイン", "Tabs & Panes"),
    ("ターミナルが入力を待機", "Terminal needs input"),
    ("ターミナルが完了", "Terminal finished"),
    ("ターミナルコマンドが入力を待っているとき", "When a terminal command is waiting for input"),
    ("ターミナルコマンドが完了したとき", "When a terminal command finishes"),
    ("ターンを折りたたむ", "Collapse turns"),
    ("ダーク", "Dark"),
    ("チャット、入力欄、Markdown プレビューの幅", "Width of chat, composer, and Markdown previews"),
    ("チャットとペイン", "Chat & panes"),
    ("チャットに表示するエージェントの作業量", "How much of an agent's work the chat shows"),
    ("チャットのアウトライン", "Chat outline"),
    ("チャットの表示", "Chat display"),
    ("チャットテキストとレンダリングされた Markdown に使用されます", "Used for chat text and rendered Markdown"),
    ("ツール呼び出しを折りたたむ", "Collapse tool calls"),
    ("テーマ", "Theme"),
    ("デフォルトでAIのエージェント思考・推論ブロックを完全に展開して表示します", "Show agent thinking and chain-of-thought blocks fully expanded by default"),
    ("デフォルトの送信", "Default send"),
    ("デーモン", "Daemon"),
    ("ナビゲーション、コントロール、ラベルに使用されます", "Used for navigation, controls, and labels"),
    ("ハイライトテーマ", "Highlight theme"),
    ("ハイライトテーマ: {0}", "Highlight theme: {0}"),
    ("バックグラウンドを表示", "Show background"),
    ("バージョン", "Version"),
    ("フォント", "Fonts"),
    ("フッター", "Footer"),
    ("プラグイン", "Plugins"),
    ("プラグイン {0}", "Plugin {0}"),
    ("プラグインの操作状況: {0}", "Plugin operation status: {0}"),
    ("プラグインはホストとアプリ内で分離されずに実行されます。信頼できるコードのみインストールしてください。", "Plugins run on this host and inside the app without sandboxing. Install only code you trust."),
    ("プラグインを管理するにはホストに再接続してください。", "Reconnect to this host to manage its plugins."),
    ("プラグインホストはオフラインです", "Plugin host is offline"),
    ("プラグインログ · {0}", "Plugin logs · {0}"),
    ("プラグイン設定", "Plugin settings"),
    ("プラグイン通知", "Plugin notifications"),
    ("プレビュー", "Preview"),
    ("プロジェクト", "Projects"),
    ("プロジェクトを追加", "Add project"),
    ("プロジェクト＆ワークスペース", "Projects & Workspaces"),
    ("プロバイダー", "Providers"),
    ("プロバイダーが見つかりません", "No providers found"),
    ("プロンプト間を移動するためのアウトラインを表示します", "Show an outline for jumping between prompts"),
    ("ペインを閉じる", "Close pane"),
    ("ホスト", "Host"),
    ("メッセージを送信", "Send message"),
    ("メッセージ入力にフォーカス", "Focus message input"),
    ("モックデータでは、プラグインのログはデーモンに接続したときにだけ読み込まれます", "Plugin logs are only available when connected to the daemon"),
    ("ライト", "Light"),
    ("リセット", "Reset"),
    ("リモートホストではまだ利用できません", "Not yet available on remote hosts"),
    ("レイアウト", "Layout"),
    ("ログはまだ読み込まれていません。一覧でプラグインを選択すると読み込みます", "Select a plugin from the list to load its logs"),
    ("ログを読み込み中…", "Loading logs…"),
    ("ログを読み込めませんでした: {0}", "Unable to load plugin logs: {0}"),
    ("ログを読み込めませんでした: {0}: {1}", "Unable to load plugin logs: {0}: {1}"),
    ("ワイド", "Wide"),
    ("ワークスペースをアーカイブ", "Archive workspace"),
    ("ワークスペースパネル", "Workspace panels"),
    ("一致するプラグインはありません", "No matching plugins"),
    ("一般", "General"),
    ("上に移動", "Move up"),
    ("上のペインにフォーカス", "Focus pane up"),
    ("下にペインを分割", "Split pane down"),
    ("下に移動", "Move down"),
    ("下のペインにフォーカス", "Focus pane down"),
    ("並び順", "Sort by"),
    ("中断", "Interrupt"),
    ("作成日時", "Created"),
    ("使用状況", "Usage"),
    ("全幅", "Full"),
    ("再読み込み", "Reload"),
    ("再読み込み中…", "Reloading…"),
    ("利用不可", "Unavailable"),
    ("利用可能", "Available"),
    ("右にペインを分割", "Split pane right"),
    ("右のペインにフォーカス", "Focus pane right"),
    ("外観", "Appearance"),
    ("失敗", "failed"),
    ("完了", "Finish"),
    ("実行中", "running"),
    ("左のペインにフォーカス", "Focus pane left"),
    ("左サイドバーを切り替え", "Toggle left sidebar"),
    ("常に思考プロセスを展開", "Always expand reasoning"),
    ("戻る", "Back"),
    ("手動", "Manual"),
    ("承認、プラン、質問", "Approvals, plans, and questions"),
    ("指示", "Steer"),
    ("新しいワークスペース", "New workspace"),
    ("最後のエラー: {0}", "Last error: {0}"),
    ("最後のプロンプト", "Last prompt"),
    ("最近のログ", "Recent logs"),
    ("最近のログはありません", "No plugin output yet"),
    ("有効", "enabled"),
    ("有効化", "Enable"),
    ("有効化中…", "Enabling…"),
    ("構文ハイライト", "Syntax"),
    ("標準", "Default"),
    ("無効", "disabled"),
    ("無効化", "Disable"),
    ("無効化中…", "Disabling…"),
    ("続ける", "Continue"),
    ("表示", "Show"),
    ("言語", "Language"),
    ("設定", "Settings"),
    ("設定済みプラグインはありません", "No plugins configured"),
    ("設定項目", "Settings sections"),
    ("詳細", "Details"),
    ("詳細レベル", "Detail level"),
    ("読み込み中", "Loading"),
    ("読み込み中…", "Loading…"),
    ("追加済み", "Added"),
    ("送信", "Sending"),
    ("送信ショートカット", "Send shortcut"),
    ("通知", "Notifications"),
    ("通知を有効にする", "Enable notifications"),
    ("閉じる", "Close"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sorted_unique_source_keys() {
        assert!(EN.windows(2).all(|pair| pair[0].0 < pair[1].0));
        assert!(EN.iter().all(|(key, _)| !key.is_ascii()));
    }

    #[test]
    fn language_resolution() {
        assert_eq!(resolve("en"), Lang::En);
        for pref in ["ja", "system", "unknown"] {
            assert_eq!(resolve(pref), Lang::Ja);
        }
    }

    #[test]
    fn translation_and_substitution() {
        assert_eq!(tr(Lang::Ja, "一般"), "一般");
        assert_eq!(tr(Lang::En, "一般"), "General");
        assert_eq!(tr(Lang::En, "未登録"), "未登録");
        assert_eq!(
            trf(Lang::En, "{0}を{1}", &["{1}", "Move up"]),
            "Move up: {1}"
        );
        assert_eq!(trf(Lang::Ja, "{0}を{1}", &["項目"]), "項目を{1}");
    }
}
