# CrossDesk — AI 維護規範

## 通用軟體開發規範
- 理解先於修改：先看 README、ROADMAP、TESTING、現有架構、資料流及功能，方案不合理時自行修正。
- 最小必要複雜度：能刪除就不新增，能重用就不重寫，優先原生功能，避免重複及無意義抽象。
- 修復根本原因：不得用任意延遲、吞錯、反覆特殊條件掩蓋問題；重複失敗時重查原假設。
- 保護既有功能與資料：不得擅自移除、改變操作、破壞相容性或修改無關區域；檢查副作用。
- 以 LLM 維護為優先：清楚功能邊界、一致命名、可追蹤資料流，必要維護指引寫入原始碼。
- 自主判斷與執行：合理可逆的決策自行完成；重大、資料安全或不可逆變更才要求確認。
- 檢查與驗證：主動檢查語法、邏輯、安全、相容性、副作用；可執行時實測，不捏造結果；重複錯誤優先自動化防止。
- 單次完整交付：交付完整專案與測試方式，說明修改內容、測試結果、資料影響及已知限制。

## 架構不變量
- UI -> Command -> network -> transport -> authenticated session；UI 不直接執行網路操作。
- UDP discovery 永遠不可信，不得用電腦名稱/IP 直接授權。所有控制、影像、剪貼簿、檔案通道須在認證後才可用。
- 一次僅一個 session；取消/超時/失敗都必須釋放資源。未來有輸入時，斷線/取消必須釋放所有遠端按鍵並恢復本機操作。
- 不跨 await 持有 std Mutex guard；同時持有兩把鎖時，先 state 後 store。UI snapshot 釋放鎖後才繪製。
- 網路訊息須有版本、長度上限、逾時；未信任對端不得要求讀檔或寫入剪貼簿。
- 協定有不相容變更需提升 VERSION。新增資料格式須考慮 migration；不得 silently reset identity/trust。
- 禁止紀錄輸入內容、憑證私鑰、剪貼簿內容及配對密鑰。
- 保持單一可攜 EXE，優先 Windows 原生能力。現階段不需要 workspace 多 crate；新增模組可先在 src 下獨立，真正需要多 crate 時再拆。
- 媒體、輸入、檔案不得共用阻塞佇列；先量測再調整。
- 每次發行保留 Cargo.lock、更新文件、執行 cargo check / test / build；無執行環境就如實記錄未執行。

- QUIC 終止拒絕使用 application close code 1；先檢查 peer close reason 再本機 close。不得靠 sleep 或最終串流訊息立即 close 保證拒絕送達。

## v0.2.0 輸入不變量
- 鍵鼠資料流：物理 Hook / Raw Input -> native actor -> epoch 綁定有界佇列 -> QUIC writer -> 認證後 reader -> actor -> SendInput。不得在 Hook 中做網路 I/O，不記錄按鍵內容。
- UI 是顯示與啟用權限來源；實際接管只有 Local/Pending/Outbound/Inbound 四種狀態。每次接管附 id，只有對應 Grant 才進入 Outbound，只有對應 Inbound id 才能注入；兩端均有本機停用權。
- 先解除模式，再釋放注入按鍵；保留本機被攔截之實體按鍵的 up 抑制，防止在本機產生孤立 release。過期、溢位、失去 lease、注入錯誤均 fail closed。不可將失效資料重新排入新 session。
- Win32 原生引擎為專用訊息執行緒，hook 略過注入事件。Raw Input 註冊在 eframe UI 建立後開始，避免 winit 覆蓋 mouse target；監測註冊所有權。不要用新增延遲掩蓋 Raw Input/Hook 順序問題。
- Ping/pong 與 input 使用同一可靠 stream 的獨立 reader/writer；不允許反覆 select 丟棄部分讀取的訊息再讀下一個 header。保留 QUIC 認證拒絕 close code、JSON 信任相容與既有測試。
- VERSION=2 用於發現／Hello；保留 v1 TLS exporter labels 作為既有認證域，勿任意改變持久信任衍生流程。

## v0.3.0 剪貼簿不變量
- 僅認證後 attach；雙方另行同意才讀取新剪貼簿或接受 payload，停用／離線取消 ticket。不修改鍵鼠 Hook/Raw Input。控制通道只傳 consent，剪貼簿 payload 走獨立低優先級 QUIC bi stream；不可把檔案內容塞入控制佇列。
- 流程：Windows 序號 -> bounded format -> validated manifest -> chunk + SHA-256 -> validated staged data -> Win32 clipboard publish -> COMPLETE。接收方本機剪貼簿變更優先，輸入序號在 clipboard 開啟期間記錄以阻止回送。不要把來源絕對路徑送給對方。
- v0.3.0 使用背景預傳及 CF_HDROP，而非按需 OLE。只在所有資料驗證成功後發布；未完成批次不得成為剪貼簿內容。成功快取保留，避免 Explorer 貼上前刪除。取消不撤回已經完成的複製；部分快取盡力清理。不要自行刪除使用者文件或執行檔案。
- 拒絕 reparse point、路徑穿越、Windows 保留裝置名、重複名稱、非預期父目錄、超過配額；接收僅在自己的 cache/copy-* 目錄且 create_new，不能寫入遠端指定的任意位置。不得在狀態或日誌中寫入剪貼簿內容、完整來源路徑或檔名。
- VERSION=3，TLS exporter 原有認證標籤與資料格式不變。沿用 buildfix：check 允許必要 Cargo.lock 更新，test/build 使用 --locked。系統匣、自啟動及自動連線在後續版本，禁止提前改變啟動及控制權預設。

## v0.4.0 桌面差分不變量
- 使用者指定 DXGI GetFrameDirtyRects / GetFrameMoveRects + lz4_flex，**不使用 H.264、FFmpeg 或其他視訊 codec**。擷取、wire、UI 各自分離。D3D11 資源僅由 blocking worker 持有，Acquire/Release 及 Map/Unmap 成對。
- 移動目的矩形從當前 DXGI 紋理擷取，不直接在舊 framebuffer 上移動；須包含 Dirty 及 Move Dest。只複製必要 GPU 區域；重疊太多才合併 tiles。初始完整畫面；差分依 seq 順序，不能任意跳過。失步重新請求完整畫面，重複錯誤停止。
- 每個 LZ4 block 解壓大小由先驗證的 rect 推導，不相信對方宣告的原始長度；最大像素／rect 數／總解壓／封包長度均有限制。畫面不落地、不紀錄內容。
- 影像授權獨立於鍵鼠及剪貼簿；僅 authenticated session 啟動，接收須匹配本機觀看 request id。撤銷取消 token；斷線清空。控制優先級 10、畫面 0、檔案 -10；不把大畫面封包塞入控制流。
- 一個方向一次一個 frame uni stream，等待傳輸 ACK；UI 只保留最新重建畫面。主視窗預覽以免搶 Raw Input，原鍵鼠/剪貼簿模組不修改。VERSION=4，原身分／信任與 TLS exporter 保持。

## v0.5.0 全螢幕整合不變量
- `video_ui::Preview` 只使用 root viewport；不建第二 native window，不搶 Raw Input。視圖由已驗證的 Outbound 控制嘗試觸發，不由區網探索或未授權請求觸發。
- `input::VisualGate` 只在本機，epoch + generation 標記本次嘗試；Pending 重設，Outbound 在全螢幕及首幀繪製後才允許傳送。等候期間丟棄位移及操作，不排隊後送。純鍵鼠模式不依賴影像。
- 正常返回、緊急停止、畫面授權撤銷、失步、逾時、斷線都退出自動觀看；若畫面失效，先停用輸入再關閉 view，原 actor 負責釋放注入鍵。維持原 Scroll Lock；手動觀看 Esc 不代表自動模式攔截 Esc。
- 原影像、剪貼簿、協定、加密認證不變；不修改信任資料，不提前實作常駐或啟動持久設定。前景焦點還原遵守 Windows 規則，不強制 AttachThreadInput 或關閉系統安全機制。

## v0.5.2 最新不變量（覆蓋舊版手動逐次授權規則）
- 使用者要求移除 720p，原始像素 DXGI + LZ4，預設 10 FPS 自動全螢幕。不引入解析度切換、縮放模組、額外視窗、編解碼器或獨立游標通道。`video_windows` 恢復 v0.5.0 的原始讀回；`video_ui` 使用 NEAREST。
- `video::DEFAULT_FPS`、`FPS_OPTIONS`、`valid_fps` 統一預設與驗證；10/15/30/60 FPS 上限，靜止不重送，鍵鼠傳輸不變。`native_fps` 取代 v0.5.1 的 `fps` 設定鍵，升級預設 10，其他設定不變，之後保存最後選擇。
- `preferences` 只保存本機偏好；`ui::sync_session` 只在認證且 bridges live / input ready 後按 epoch 套用一次，不能在同一連線反覆自動重啟被停用的共享。正常斷線 reset 不得寫入偏好；新配對仍人工核對。四項功能預設 true，方向及 FPS 互斥。設定損毀 fail closed，信任文件保持原樣。
- VERSION=5（舊版不接受 10 FPS，明確拒絕混版）；TLS exporter 與身份、信任文件不變，鍵鼠及剪貼簿傳輸不變。系統匣、登入自啟動、自動連線仍列後續。

## v0.6.0 最新不變量（覆蓋舊版規則）
- 原始解析度、60 FPS 預設，唯一可選 FPS 15/30/60/90；不新增縮放、視訊 codec。舊 10 遷移為 60，其餘有效值保存。VERSION=6，身分/信任不改。
- `resident::Runtime` 是唯一設定/epoch 套用與重連狀態來源；UI 和背景共享 mutex，禁止持有核心鎖跨 await。斷線不回寫橋接重設值；緊急停用保存。
- 自動連線只根據已信任的完整指紋與區網探索，network 進入 session 前後重新檢查信任及取消 token。手動中斷暫停本次重連；移除信任清除自動對象。不得自動確認新裝置。
- 系統匣由 UI 執行緒建立，背景 worker 透過 Win32 喚醒同一 root，不靠隱藏視窗 repaint，不建立第二 render window 或註冊 Raw Input。全螢幕返回時先處理退出 viewport 命令再隱藏。Tray exit 停止重試、取消 session、正常 Drop。
- Windows HKCU Run 僅在明確勾選時寫入，取消只刪本程式值。不要求管理員、服務或任務排程。新開機/自動連線功能預設關閉，既有四授權預設開啟且記憶。
