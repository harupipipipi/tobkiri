# Tobkiri Harness を使い始める

Tobkiri Launcher から最初の会話を送り、後で同じ履歴を開くまでの手順です。
インストール方法と対応 OS は [Launcher 起動ガイド](../../../docs/tobkiri_launcher_start.md) を確認してください。

## Launcher で Setup と起動を行う

1. macOS では DMG の **Tobkiri Launcher.app** を **Applications** にコピーし、Finder から開きます。
2. **Open Setup** を選び、表示された Profile と権限を確認します。承認する場合は確認欄を選択し、
   **Activate Tobkiri Harness** を選びます。**Verify activation** が表示されたら、確定済みの Profile を照合します。
3. PackVM を使う配布版では、**Packs → Tobkiri Host Pack Control** の **PackVM lifecycle** で
   準備を行います。インストーラーの版に対応する手順と、表示される取得元・容量・承認内容を確認してください。
4. **Home** に戻り **Launch Tobkiri Harness** を選びます。ブラウザがアクセスを求める画面を表示したら、
   Launcher に表示される対象を確認して承認します。通常のブラウザアクセス要求は2分で期限切れです。

ブラウザのアクセス要求、ログイン後のセッション、個々のツール操作の承認にはそれぞれ別の期限と権限があります。
ツールの操作が承認を求めたときは、専用の承認ウィンドウで内容を確認します。

## Provider とモデルを選んで会話する

1. Harness の **Settings** で使う Provider を選び、接続先とモデルを登録します。使用する Provider が必要とする
   場合は API キーもここで保存します。OpenAI 互換サーバーを使う場合は、そのサーバーの base URL と
   公開するモデル名を設定します。
2. 設定を保存し、新しい会話でそのモデルを選びます。メッセージを入力し、送信すると応答が表示されます。
3. 保存された会話は、同じ Profile で履歴から開けます。履歴が見つからない場合は、起動時の Profile と
   選んだ会話が一致していることを確かめてください。

接続先の設定は [AI Providers ガイド](ai-providers.md) を参照してください。
Setup が Runtime の照合や起動を止めた場合は [Launcher 起動ガイド](../../../docs/tobkiri_launcher_start.md)
の復旧手順を使います。

## Web UI のソースを編集する

同梱の Web UI のソースは `webapp/` にあります。リポジトリのルートから開発サーバーを開始します。

```bash
cd tobkiri_runtime/ecosystem/defaultspack/webapp
npm ci
npm run dev
```

製品に同梱する `ui/` のアセットは [Web shell の再生成手順](vendored-assets.md) に沿って更新します。
