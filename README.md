# Telegram Local Downloader Bot

这是一个个人本机使用的 Telegram bot。把支持的视频链接发给 bot 后，它会保存到本机下载目录。Bilibili 使用内嵌 `bbdown-core` crate，YouTube 和网页保存调用本机工具。用 `/html URL` 保存网页的离线 HTML，或用 `/pdf URL` 保存 PDF。微信公众号文章默认保存为离线 HTML。

## 功能

- 同一个 Bilibili BV 的全部分 P 下载完后，可在完成消息点 **Join all parts**。库里已有的分 P 可在 `/file` 选中后点 **Join Bilibili parts**。Bot 会核对每个 CID，把兼容的音视频流原样复制到带章节的 MKV，保留原文件。字幕和弹幕可单独选轨。有可合并的外置文字字幕和弹幕时，还会保存一份整合 ASS，内嵌在 MKV 中并另存为外置文件。配套 NFO 记录每个 CID 对应的时间段，以便后续下载时去重。
- 普通消息中的 Bilibili 链接通过 `BBDown-rust` 的 `bbdown-core` crate 解析和下载，保存到视频下载目录，并默认保留 XML/ASS 弹幕 sidecar。多 P 视频（包括 URL 显式带 `?p=N`）会询问下载指定 P 还是全部 P；单 P 视频不弹此选择，除非还可选择整个 UGC 合集。选择消息显示当前 P 的标题。由成员视频或带 UP 主 ID 的空间合集／系列链接进入时，`Entire collection` 按钮会在解析成功后标出找到的分 P 数，包含同一视频内的多个 P。查询超时或与已知合集条目数不符时，按钮省略数字。
- Bilibili 番剧和 intl 链接走内嵌 plan/download API；`ss/md` 系列入口会先提示选择最新一集或全集。
- 番剧按所选剧集分别规划播放地址，最多同时解析 2 集，每集有独立的 60 秒期限；全集不再共用一分钟总期限。规划进度显示已完成集数，单集失败或超时会报告具体集号并终止其他在途规划，结果仍按原剧集顺序下载。
- 番剧全集或多 P 视频命中已下载条目时，可以选择 `Skip downloaded`，仅跳过当前 sidecar 精确匹配 CID/EPID、且音视频流满足下载模式的剧集或分 P，并继续下载其余条目；`Cancel entire job` 才会取消整个任务。跳过选择保存在队列中，恢复时会重新核对现有文件；若等待目录锁期间计划发生变化，任务会停止并提示重试，由队列重新验证计划。字幕、弹幕或封面单独下载模式不提供这个跳过选项。
- 番剧下载进度和最终结果会区分下载阶段完成、已验证保存、失败、未开始、被中断和已有跳过的集数，并列出失败集号与最后报告的阶段。失败摘要位于长日志之前，队列会保存当前尝试的逐集状态；重试清空本轮计数。下载阶段完成不代表可播放文件已经合并、验证并发布；某集的终态错误仍会停止本轮下载，后续未开始的集不计为失败。
- 在配置的唯一所有者私聊中发送 Instagram 或 X 链接，Bot 会在 Mac 保存媒体，并以文件形式回复原消息。支持 Instagram 帖子、Reel、单条 Story／Highlight、主页头像和 X 帖子中的视频。用 `/story <Instagram 主页链接>` 下载该账号当前可见的全部 Story。见 [社交媒体下载与原文件回复](docs/social-media-downloads.md)。
- 普通消息中的 Bilibili `opus` 文章链接会规范化为 `www.bilibili.com/opus/<id>` 并保存为 PDF。
- 私聊中可以用 `/bbdown login`、`/bbdown status`、`/bbdown logout` 管理 BBDown 使用的 Bilibili 登录态。
- `/help` 会显示 bot 支持的命令；启动时也会向 Telegram 注册 slash command 提示。
- `/queue` 查看可操作的持久任务；可以恢复中断任务，也可以重试或取消失败任务。取消后保留已下载文件和暂存片段，任务记录移入 `/queue history`。重启后需要重新选择的任务会重新显示选择项；下载计划或媒体规格变化时，bot 会暂停并要求确认。
  队列会保留重复检查取得的标题；单条视频重复确认时会尝试补齐所选流的画质和预估体积，并标为 Preview。缺少精确流大小时，可以根据码率和时长显示标为 about 的估算值；失败或中断任务会显示原因，流信息不可获取时仍保留已取得的标题。预览不代替执行前的计划核验；旧记录没有保存详情时，需要 Resume/Retry 才能刷新。
- 可选的 Cloudflare 接收模式把 Telegram 更新先写入 D1，再通过休眠 WebSocket 通知本机；断线后经 HTTPS 补领。本机落盘后才确认接收，Telegram 回复仍由本机直接发送。
- 启用云端模式后，`/file` 打开文件管理 Mini App：扫描下载根目录、搜索和选择媒体、预览整理方案，再确认移动视频及可靠关联的附件。旧消息线索可用于补齐 NFO，无需重新下载完整视频。
- Metadata recovery in `/file` analyzes selected videos or a bounded batch from the current library. It reuses saved source identities and metadata-only Bilibili queries, offers explicit choices for ambiguous parts, and previews missing NFO fields before confirmation. Existing custom metadata and file locations are preserved; renaming and moving remain separate operations. Continue to the next batch when the report shows remaining items, or analyze only deferred items when the time budget ends. Submitting proposed updates opens Requests, where preparation status and the confirmation preview appear, including when another open tab sends the queued request.
- Optional UGC membership and collection-order enrichment uses bounded resolver calls: 1 MiB per response, at most 64 requests per collection resolution, 512 raw archives, 512 expanded pages, and 4 MiB of result strings. If membership lookup reaches a limit or deadline, recovery keeps base metadata; if collection-order lookup reaches one, it keeps verified membership without order. These limits cover only the optional UGC lookups; the source-video query and other metadata paths retain their existing behavior.
- In `/file`, choose **Refresh danmaku** for selected Bilibili videos or refresh the current library, review the eligible/skipped items, then confirm in Requests. The Mac merges current comments into the saved XML, retains locally saved comments missing from the remote response, and regenerates recognized ASS with the configured styling. Videos are never downloaded or rewritten. Missing/ambiguous source identities and unsupported existing sidecars stay untouched with an explanation. **Preview remaining videos** continues only failed or deferred entries in another explicitly reviewed batch; no automatic refresh schedule is added.
- Requests provides file, library-migration and video-staging-cleanup review, confirmation, and cancellation. Cancelling an unexecuted preview is saved on the Mac and never changes media; executing migrations retain their existing stop controls. Organizing contains operation forms and ongoing work. Settled results move to the searchable History view, which uses bounded recent Mac records and a cached snapshot rather than a permanent cloud archive. Missing history does not prevent rescanning the media library.
- In `/file`, open **Video staging**, choose a library and press **Scan staging** to inspect recorded temporary video downloads. Select eligible attempts, press **Preview cleanup**, then confirm or cancel in Requests. Confirmation permanently discards the selected fragments; retrying the task may require a fresh download. Active writers, migrations, completed unpublished downloads and unsafe or unknown ownership stay protected with an explanation. PDF downloads and Music staging/originals are outside this view. Scans run on the Mac only when requested; retention remains permanent unless the user confirms cleanup.
- An uncollected video can be explicitly marked as standalone, or returned to unreviewed, through the same preview/confirmation flow. The declaration travels in its NFO and only suppresses the missing-collection reason; unavailable files, incomplete metadata, and uncertain matches still need attention.
- `/settings` 管理多个媒体库及默认下载分类；`/file` 可选择媒体库，并通过“下载到这里”提交视频或合集。每个任务在入队时固定保存位置，之后修改默认设置只影响新任务。
- Registered absolute library paths are the source of truth across restarts. Device and inode values are captured again for the running queue and file operations, so a device-number change after reboot does not make an existing library unavailable. Missing or unreadable paths remain registered and unavailable; active operations still reject directory replacement. Upgrading the binding-token format requires reopening the Mini App and regenerating old previews before confirmation.
- `/settings` also shows saved Bilibili credential types and the current login attempt. Start Web, TV or access-key login there, then scan and confirm in the owner's Telegram chat. Cancel applies to the displayed attempt; logout requires confirmation and the displayed credential revision. QR codes, authorization links and credentials stay off Cloudflare. The snapshot reports saved credentials, not a live validity check; older or stale snapshots require refresh before scoped actions.
- Optional `.torrent` uploads and magnet links use the existing local qBittorrent service. `/torrents` browses qBittorrent tasks (eight per page, up to 20,000 tasks) with progress and pause/resume controls; choosing a task adopts it in place and opens the existing card for optional Music selection. Bot-submitted torrents request every file; adopting an existing task preserves its current priorities. Catalog actions do not resubmit, move or delete payloads. Payloads remain available for seeding; only explicitly confirmed, completed audio is copied into the Music pipeline. `/torrents saved` lists retained bot records and `/torrents TASK_ID` recovers a saved card; `/magnet LINK` is also supported. See [torrent downloads and Music imports](docs/torrent-music-import.md).

New Bilibili collection and season plans publish media and related files directly
inside one collection folder. Ordered filenames retain the part number and stable
source identity; NFO, subtitles, danmaku and artwork follow their media stem.
Downloading all subtitles, danmaku or covers for a collection uses the same flat
layout, including season folders.
Previously approved tasks keep their legacy output recipe when resumed.

Standard organized filenames use `P001 - Episode title - [source-id] - [1080p h264]`
inside the collection directory; the collection title is not repeated in each
filename. Orders use at least three digits. Standalone filenames omit the order
prefix, and unknown source or specification fields are omitted. NFO retains the
full title and part identity. When a filename needs shortening, only its readable
title is shortened with an ellipsis at a complete grapheme boundary. Source IDs,
order, known specifications, matching sidecar suffixes, extensions and KeepBoth
suffixes retain their reserved space. Media and associated sidecars share one
stem, including under KeepBoth. Review the complete paths before confirming a
rename or organization operation.
KeepBoth tries at most 10,000 primary filename candidates. Exhausting that range
reports an error and retains the staged download for recovery.

New Bilibili collection plans use the V2 naming recipe; resumed legacy plans keep
their reviewed recipe. Bot-owned FFmpeg mux outputs and single-media YouTube
staging outputs use the shared formatter before publication. SDK-owned Bilibili
primary outputs, multiple-media YouTube outputs, and outputs without a recoverable
source identity retain their provider names so existing recovery behavior remains
available. Use **Organize selected** to standardize those files later.

To flatten an existing nested collection, open `/file`, select its videos, choose
**Organize selected**, and choose the parent destination directory. The preview
places known collection members directly in one collection folder, including
multi-part entries. Review the media and associated NFO, subtitle, danmaku and
artwork paths before confirming; no video is downloaded or transcoded again.
If collection metadata is missing, use metadata recovery first. Only selected
items and reliably matched sidecars move; ambiguous assets stay at the source.
A partial batch can be resumed with the same preview rather than starting again.
- 媒体库迁移支持整库或选定媒体，连同 NFO、弹幕、字幕和封面一起复制、校验及转移；未完成任务和暂存文件需要单独勾选，默认保留在原库。迁移提供暂停、继续、停止剩余项及重试失败项，原库不会自动取消登记。
- macOS 上队列索引和记录通过 File Provider 协调读写，云端占位内容可在读取时按需物化。若系统无法协调访问，bot 会提示检查 Finder 中隐藏队列目录的下载状态并重试；读取失败不会清理队列或 staging 数据。
- 普通消息中的 YouTube 链接调用 `yt-dlp`，保存到视频下载目录，并尽量写入 metadata、封面、字幕和媒体库 sidecar。
- 普通消息会从整段文本里扫描 HTTP(S) URL；标题、说明和 URL 外层标点会被忽略。
- 视频下载会先写入隐藏 staging 目录，成功后再移动到最终目录；如果可从 URL 识别到本地已有相同 YouTube 或 Bilibili 视频，bot 会先提供两者并存或取消，只有能唯一定位现有文件时才同时提供覆盖按钮。
- 普通 HTTPS 微信公众号文章链接会保存为单个离线 HTML。图片内嵌，支持点击查看原尺寸和横向浏览文中的滚动卡片，页首保留微信公众号原文入口。
- `/html URL` 用本机 Chrome 和固定版本的 SingleFile 保存单页快照，将可取得的图片、样式和字体放进一个 HTML 文件。网页脚本只在抓取时执行。保存后的文件可以滚动和缩放，依赖原站脚本的交互可能失效。
- `/pdf URL` 调用 uv 管理的 Python Playwright helper，使用系统 Chrome 打印 PDF，也可以用于微信公众号文章。已入队的 PDF 任务恢复时仍保存为 PDF。在配置的所有者私聊中，新提交的文档任务保存并校验完成后，Bot 会用 HTML 或 PDF 文件回复提交链接的那条消息。Telegram 未确认附件送达时，完成消息会说明情况，文件仍保存在本机。
- 启用本地知乎++ 桥接后，所有者私聊中的知乎文章和回答可从已登录的本机客户端取得正文和配图，并离线排版成 PDF。已有正文导出也可以用同一工具生成 PDF。 [知乎 PDF 配置与使用](docs/zhihu-structured-pdf.md)
- 全局并发由配置控制，超出的任务会排队。
- 外部命令会流式采集 stdout/stderr，并监控输出目录文件大小；长时间无输出且无文件增长会自动失败，避免任务一直停在 `Started`。
- 任务开始后会发送一条状态消息，后续下载/混流进度会尽量通过 Telegram edit message 在同一条消息中刷新；视频 plan/metadata 解析完成后，同一条消息会持续显示已选媒体的预估大小、分辨率、帧率、视频/音频编码和全集条目数。上游未提供大小时会明确显示 `unknown`，混合已知与未知流时显示 `at least`，不会用码率伪造精确文件大小。
- 持久任务记录保存在视频和 PDF 下载根目录下的隐藏私有队列目录；完成后，任务记录会移动到已发布文件旁边，并保存主媒体文件的 SHA-256。视频下载失败或取消时，隐藏的私有 staging 尝试目录会永久保留，后续成功任务也不会清理它。

## 媒体库附件与 NFO

媒体库扫描优先读取 NFO 中明确列出的本地附件。每项用一个重复的 `tvd_attachment` 元素声明，值必须是同目录的文件 basename：

```xml
<movie>
  <localfilename>Film.mkv</localfilename>
  <tvshowtitle>Collection name</tvshowtitle>
  <thumb>封面.jpg</thumb>
  <tvd_attachment role="cover">封面.jpg</tvd_attachment>
  <tvd_attachment role="subtitle">Русский.srt</tvd_attachment>
  <tvd_attachment role="subtitle">Sous-titres français.srt</tvd_attachment>
  <tvd_attachment role="danmaku">danmaku.xml</tvd_attachment>
</movie>
```

Supported roles are `cover` (`jpg`, `jpeg`, `png`, `webp`), `subtitle` (`srt`, `vtt`, `ass`) and `danmaku` (`xml`, `json`, `txt`, `ass`). Basenames may contain Unicode and spaces, up to 255 UTF-8 bytes. Paths, traversal, URI values, remote assets, symlinks, primary media, NFO files and private queue files are not attachments. A declaration must resolve to exactly one regular file in the same directory and match its role. Equivalent filename/role declarations across NFO sources of the same media owner form one claim, while all source NFOs remain associated. Conflicting roles or claims from different owners remain unattached as ambiguous. Each NFO is limited to 128 attachment and local-thumb entries and the existing 1 MiB sidecar read cap; an over-limit manifest is rejected as a whole.

For older libraries without declarations, conventional bare covers, language-tagged subtitles and danmaku sidecars are associated only in a complete leaf directory with exactly one primary media file. Other or ambiguous files stay untouched. A remote `<thumb>` value is ignored and never fetched; a safe local basename can be used as cover artwork.

Declaration reads share the scan's 120-second deadline. An expired scan stops reading further NFO sources and preserves incomplete scopes; previously indexed rows in those scopes remain unavailable until a complete rescan can verify them.

Conflicting declarations also revoke tentative filename-based ownership, so organizing one video cannot move contested artwork. When a migration relies on undeclared legacy ownership, its projected destination must remain a complete single-primary leaf; an explicit, verified NFO declaration can preserve ownership in a shared directory.

When NFO output is enabled and a new NFO is created, Bilibili and YouTube downloads include local attachment declarations. Existing NFOs are not replaced by download metadata. Final publication remaps local NFO references for both providers when KeepBoth changes their filenames. Confirmed organize or rename operations update `localfilename`, attachment declarations and local `<thumb>` references in the same durable operation; scans and previews do not write NFOs. Unknown NFO fields and clear source IDs are preserved. Missing `tvshowtitle` is filled from collection metadata. Migration keeps references when basenames stay stable and skips a KeepBoth rename when it cannot safely update a reference.

Migration checks every attached NFO source before allowing a KeepBoth rename. Custom XML/ASS danmaku refresh requires a verified declaration in the captured authoritative NFO, resolved with the filesystem's case and normalization rules. An existing custom output without that proof causes a skip rather than an unrelated canonical output.

## 配置

复制示例配置并填入 Telegram token：

```sh
cp config.example.toml config.toml
```

`config.toml` 包含本机路径和 token，已经被 `.gitignore` 忽略。示例配置使用 `~` 表示当前用户 home；程序也支持在路径开头使用 `~`、`$HOME` 或 `${HOME}`。默认下载目录是：

- 视频：`~/Movies/Downloads`
- 网页文档（PDF 和离线 HTML）：`~/Documents/Downloads`（`downloads.pdf_dir`）

通用 HTML 归档使用单独安装的 SingleFile CLI。按 [固定版本构建说明](vendor/single-file-cli/VENDORING.md) 构建后，将可执行文件放在 `tools.single_file` 指定的路径。默认路径是 `~/.local/lib/telegram-video-downloader/libexec/single-file-2.31.0`。

`telegram.allowed_chat_ids` 必须配置为允许使用这个 bot 的 chat id。个人私聊通常是你的用户 chat id；群组使用群组 chat id。确实需要临时放开时，可以显式设置 `allow_all_chats = true`。

云端文件管理仅支持单一用户私聊。示例配置中的 `[cloud]` 默认保持注释，未配置时继续使用现有长轮询。云端资源、私有密钥和 webhook 切换步骤见 [Cloud ingress and file management](docs/CLOUD_FILE_MANAGEMENT.md) 和 [Cloud Worker](cloud/README.md)。本地测试和构建不会切换 webhook 或重启已安装的 bot。设置和迁移说明见 [媒体库管理](docs/MEDIA_LIBRARIES.md)。

`pdf.auto_domains` 默认包含 `mp.weixin.qq.com` 和 `zhihu.com`。微信公众号文章优先使用 HTML 归档，独立于该列表。知乎专栏文章、问题及单条回答链接可直接发给 Bot 自动保存。已有显式 `auto_domains` 配置继续使用原列表，可在列表中加入 `zhihu.com` 启用。Bilibili 视频和 YouTube 链接优先走视频流程。Bilibili `opus` 文章链接会自动保存为 PDF，并丢弃分享 query 参数。它的打印样式会隐藏页面导航、目录、分享和反馈控件，保留作者、标题、正文、图片和版权信息。

在配置的唯一所有者私聊中，知乎正文捕获可复用 Mac 上 `~/.config/telegram-video-downloader/zhihu-chrome` 的专用 Chrome profile。其它任务使用匿名会话。登录完成后请退出这个 Chrome 实例，以便 Bot 使用该 profile。知乎任务按顺序捕获，等待时不占用其它下载的并发额度。登录页、限流页和没有正文的页面会报告失败。默认 PDF helper 随 Bot 构建，`tools.pdf_helper` 仍可指定自定义脚本。

`video.subtitle_languages` 默认按中文、英文、日语优先。YouTube 会先找人工字幕；如果这些语言没有人工字幕，再使用自动字幕。`write_nfo = true` 会为视频生成同 basename 的 `.nfo`，`keep_sidecars = true` 会让 yt-dlp 保留 `.info.json`、`.description` 和封面 sidecar。

重复视频检测会单次扫描视频文件名与同 basename sidecar，建立媒体 ID 索引后复用。YouTube 使用 URL 中的 video id；Bilibili 会先使用 URL 中的 `BV...` / `av...` / `ep...`，再通过 `bbdown-core` metadata API 解析所选条目的 bvid、aid、cid 和 epid，不请求播放地址，因此 `b23.tv`、`bili2233.cn` 短链和番剧条目也可以在下载前弹出重复选择。Bilibili 的 bvid/aid 可能同时对应多个分 P，只用于提示存在相关文件；只有单条下载计划的 cid/epid 能由 NFO 或 info JSON sidecar 证明并唯一匹配一个现有文件时才允许覆盖，文件名里的 cid/epid 只用于重复提示。全集和歧义匹配不会显示覆盖按钮，服务端也会再次拒绝不安全的覆盖请求。实际下载使用的 plan 还必须保留确认时的精确 cid/epid，否则任务中止。覆盖时，bot 会先把旧媒体及明确属于同 basename 的 sidecar 移入本次事务独占的隐藏备份目录，再从已取得的文件重建严格身份索引；无法明确归属的裸 `danmaku.*`、`subtitle-*` 或 `cover-*` 文件不会被旧文件清理误删。目标缺失、metadata 不可读、身份变化、路径被重新占用或新增歧义都会拒绝覆盖并尝试恢复原文件。如果单个已完成任务意外产出多个主媒体文件，bot 会保留旧文件并把全部新产物按“两者并存”提交，避免清理 staging 时丢失下载结果。检测失败时任务仍走 staging keep-both 移动，避免直接覆盖最终目录里的同名文件。

覆盖按钮生成时会以 `O_NOFOLLOW` 打开并持有现有媒体文件，直到任务完成，避免确认后删除并复用 inode 的同路径文件继承覆盖授权。旧媒体备份保留原文件名；完整视频覆盖会先提交主媒体，再提交 sidecar，对每个已提交输出执行 `fsync`，然后为其在事务目录创建同 inode 的硬链接锚点，并以“完整写入临时文件后原子交换”的方式把 recovery manifest 从 `acquired` 切换为 `committed`。只有这些输出内容和 committed recovery state 都持久化后才会删除旧备份。旧备份全部安全清理前锚点始终存在，因此输出路径即使被删除也不能把已记录 inode 转让给无关替换文件。最后一次输出验证后，包含 manifest 和全部锚点的事务目录会整体原子移入受控删除隔离区；崩溃恢复不会看到只删除了一部分锚点的 committed 事务。bot 每次启动都会扫描这些受控事务；正常任务还会在持有跨进程输出锁时，把 `.telegram-video-downloader-control` 私有目录里的恢复状态通过原子文件替换写为 dirty，只有任务和恢复都干净结束后才写回 clean。控制目录由绑定根目录和控制目录 inode 的 owner 记录认证，状态文件要求私有权限且硬链接数为 1；升级时旧根目录 marker 只读检测并触发一次恢复扫描，不会被修改。后续任务只在标记不干净时再次递归恢复，避免每次下载前后都完整扫描媒体库。`acquired` 事务只在目标路径仍为空时回滚，路径被占用时保留全部对象供人工处理；v3 `committed` 事务只有在当前输出仍与持久锚点相同、且 manifest 身份一致时才完成清理；没有锚点的旧 v2 committed 事务会 fail closed 并保留备份。视频目录里的持久锁文件会跨 bot、`--replay-message` 和启动恢复进程串行化输出事务。无法识别的旧版备份目录、结构异常的事务和无关的不可读子目录会分别保留或跳过并写入日志，不会误删文件或阻止其他事务恢复。

Bilibili 下载和登录不需要本机 `bbdown` 可执行文件；项目直接依赖 `BBDown-rust` 的 `bbdown-core` crate。bot 会关闭 crate 内置 mux，再通过配置的 `tools.ffmpeg` 执行受统一超时和进程管理约束的 mux，同时负责 NFO、staging 和重复文件处理。外层 Bilibili worker 使用独立进程组且不受外部命令总截止时间约束；worker 内的 ffmpeg 继承该进程组，同时仍保留自己的总超时和 idle timeout。worker 持有由 bot 提供的父进程存活通道；bot 遇到 `SIGTERM` 会正常关闭运行时，异常退出则会关闭通道，worker 随即终止自己的完整进程组。ffmpeg 及 wrapper 后代还会继承一个独立的关闭 fence，只有该 fence 和命令输出都关闭后才允许提交 mux 结果；wrapper 提前退出、父任务显式终止或 command future 被取消时都会清理整个 worker 进程组，因此 mux 不会脱离 worker 继续写文件。mux 前会绑定每个原始流文件，并在输出目录下创建权限为 `0700`、带 fsynced recovery manifest 的任务私有 staging 目录；ffmpeg 通过继承的文件描述符读取这些已绑定输入，并只接触 staging 里的已绑定空输出文件，因此输入路径被替换也不会改变实际读取对象，公开目标路径在 mux 期间保持不存在。ffmpeg 成功后，bot 会 `fsync` 同一输出对象，再通过原子 no-replace rename 发布到最终路径，并在事务目录创建同 inode 的输出锚点。每次删除原始流前都会复验所有输出和锚点；最终验证后才整体提交事务目录。强制终止时，启动恢复会丢弃未发布的 partial mux，或通过锚点恢复已发布输出并继续清理剩余原始流；路径被无关文件占用时会保留事务和锚点供人工处理。身份绑定的文件或目录清理会先把目标整体原子移入私有隔离区，确认仍是预期 device/inode/type 后才删除；隔离区在父目录持久化 terminal tombstone，目录删除后才移除 tombstone，因此 manifest、目录或锚点清理任一步崩溃都能继续。竞态替换对象会恢复或保留，不会被误删。FLV concat mux 使用每次任务独占并通过文件描述符传给 ffmpeg 的隐藏临时清单，不会覆盖或清理下载目录里同名的用户文件。

staging 下载成功后会先持久化身份绑定的 `.retained.json`；Bilibili worker 会在向父进程报告成功前完成这一步。随后发布流程在写入 `.publication.json` 前 `fsync` 每个源文件，再从最深层源目录逐级同步到任务 staging 根目录；发布所需的最终目录也会通过绑定父目录逐层创建并立即持久化。正常发布完成会连同 staging 一起删除完成标记。若一次已完成下载超过 4096 个发布文件，或 recovery manifest 超过 512 KiB，bot 不会删除耗时下载得到的产物，而是保留该标记并返回人工恢复路径。后续启动恢复会校验并保留该目录，把它记录为不需重试的终态，因此不会误删产物或让全局恢复状态长期保持 dirty。

区域受限或 intl 番剧可以配置 `playurl_mode`、`restricted_area`、`restricted_area_proxies`、`restricted_api_proxies`。为兼容旧配置，`bilibili.extra_args` 和 `bilibili.global_args` 里的已知 BBDown-rust 全局项也会被 direct API 读取：endpoint base、`--playurl-mode`、`--restricted-area`、restricted proxy 和 `--request-timeout-seconds`。单值参数按 `extra_args`、`global_args`、结构化字段的顺序覆盖；restricted proxy 参数保持累加。`bilibili.download_args` 仅保留 `--only audio|video|subtitle|danmaku|cover` 和 `--audio-only`/`--video-only` 这类下载模式迁移。其余旧 CLI 参数、任何非空 `bilibili.plan_args`，以及 `video_dir/BBDown.config` 都会在启动时明确报错，必须迁移到结构化 `config.toml` 设置后再运行，避免 direct API 静默忽略旧行为。

When `bilibili.danmaku.enabled = true`, the bot asks `bbdown-core` to write the configured formats, which default to XML and ASS. With both sidecars available, it renders ASS from the reported XML. Identical scrolling comments in the same direction are grouped within `merge_window_ms` of the first comment (default 1500, range 0–10000). A group starts at its first timestamp and displays the total in a small suffix such as `(10)`. Large groups gradually grow up to 1.3× the normal font size. Fixed comments remain individual.

The renderer places each comment using its own height and the estimated positions of other comments while they are visible. After an initial placement, it can reposition comments based on both earlier and later events. Collision scores use the time each pair spends overlapping on screen, including the different display durations of scrolling and fixed comments. Multiline comments occupy extra vertical space for their own duration. When the renderer cannot find a non-overlapping placement, it skips the event. Every rendered event keeps its start time and duration.

The existing `font_scale`, `opacity`, and `display_area` defaults are 3×, 70%, and the top half of the screen. Their valid ranges are `0 < font_scale <= 10`, `0 <= opacity <= 1`, and `0 < display_area <= 1`. Set `merge_window_ms = 0` for legacy bot rendering. ASS-only downloads use legacy styling because the paired XML is unavailable. For saved media, **Refresh danmaku** appends new comments to the original XML and rebuilds recognized generated ASS after confirmation. It checks grouped ASS against its XML source and recorded renderer version, including after a refresh interrupted between the two writes. Custom ASS, ordinary subtitles, and video files are preserved.

The bot uses [danmaku-renderer](https://crates.io/crates/danmaku-renderer) from crates.io. It writes the v4 layout marker for new grouped ASS and can verify v1–v3 sidecars from their XML before replacing them. The same crate's CLI writes ASS to stdout and accepts a file or `-` for stdin.

```sh
cargo install danmaku-renderer --version 0.1.0 --locked --features cli
danmaku-renderer --font-scale 3 --opacity 0.7 --display-area 0.5 episode.xml > episode.preview.ass
```

The pinned SDK decodes plain, raw DEFLATE, zlib, and gzip danmaku payloads
before XML validation and ASS conversion. Malformed, truncated, or oversized
payloads produce an explicit SDK error instead of silently generating a
header-only ASS from compressed bytes.

`bilibili.auth.credential_file` 是 `bbdown-core` credential 文件，默认写到 `~/.local/state/telegram-video-downloader/bbdown-credentials.json`；可选的 `credential_profile` 会选择同一文件里的 profile。`credential_file` 的直接父目录不能是符号链接；需要使用链接目录时，请配置其解析后的真实目录。`/bbdown login` 默认等同 `/bbdown login web`，会直接创建并轮询 Web QR；`/bbdown login tv` 会保存 TV 专用 `tv_access_key`；`/bbdown login access-key` 通过 BiliPlus 获取 Bilibili 授权 QR 和链接，用户使用 Bilibili app 扫码并确认后，bot 自动轮询并保存通用 `access_key`，不再要求复制 callback URL 或凭据消息。BiliPlus 会参与该授权流程；登录请求不携带现有 cookie 或 access key，二维码和授权结果不会写入普通日志。此流程受 `login_timeout_seconds` 限制，过期、失败和 `/bbdown logout` 会终止轮询；通用 access key 与 TV 专用 key 分开保存。`/bbdown status` 通过 crate API 检查 cookie、`access_key` 和 `tv_access_key`；`/bbdown logout` 清理当前 credential/profile，并兼容删除旧版 bot Web cookie state。legacy cookie migration、fresh login 和 logout 使用同一个常驻、`O_NOFOLLOW` 打开的跨进程锁文件。该文件通过两个交替写入、`fsync` 的固定大小槽位保存认证 epoch，并能从旧版有界 append log 自动迁移：登录开始时冻结当前 epoch，写入凭据前必须仍匹配；status、登录成功和 logout 的最终 Telegram 回复会在持有同一跨进程锁时重新核对 epoch。这样并行进程既不能在 logout 后用等待中的登录重新创建凭据，也不能在凭据变化后发送过期的“有效/成功”回复。

`bot.progress_update_seconds` 控制进度回复频率，默认 5 秒。进度通道只保留最新状态，Telegram 按该间隔合并刷新，不会因全集任务的高频事件积压消息。视频计划解析得到的媒体摘要会作为进度上下文保留，后续速度、文件增长、下载和 mux 阶段更新不会覆盖它。YouTube/PDF 外部命令会刷新文件增长快照；Bilibili 会转发 `bbdown-core` 的关键 plan、download 和 mux 阶段。`bot.command_timeout_seconds` 是单个外部命令的总超时；direct Bilibili 下载不受这个总时限约束，而是把 `bot.command_idle_timeout_seconds` 作为媒体读取 idle timeout 传给 `bbdown-core`。Bilibili API 请求仍受独立的 request timeout 约束，bot 调用的 ffmpeg 等外部命令仍受总超时和 idle timeout 约束。

Video preparation and plan inspection also report metadata resolution, existing-media checks, and planned episode counts before media transfer begins. Slow duplicate checks show progress at the configured interval; checks that finish sooner add no progress notice. Queueing, planning, and downloading reuse the status message. Queue plan inspection and download share one coalescing progress channel and the same `bot.progress_update_seconds` timer. Slow planning updates include elapsed time. If no status message is available, the first successful progress send becomes the message reused by later edits; an edit failure defers replacement to a later progress update. Replacement messages are also reused for plan confirmation, cancellation, and the final result. Slow Telegram responses cannot trigger nearby catch-up edits.

Per-entry Bilibili attempt state is saved in batches at that same configured interval, with forced saves at attempt snapshots and progress-channel closure. Queue completion counts include already-present entries and verified outputs; raw downloaded streams remain pending finalization. Optional queue summaries and error details share the remaining page text budget so task actions and history navigation remain available.

Bilibili all-episode and missing-episode jobs keep one queue item and execute episodes independently. Each successful episode is muxed, verified, and published before the next episode starts. Temporary episode errors receive at most two additional attempts; HTTP 403 retries resolve a fresh play plan using the configured resolver. Retry progress edits the existing message at the configured interval. Exhausted episode errors record the episode number, stage, error, and attempt count, then allow later episodes to proceed. Authentication, local storage, permission, and filesystem identity failures pause the group instead.

Normal Bilibili video links ask whether to download one page or all pages, including links with an explicit `?p=N`. The single-page choice uses the linked page, or P1 when the link has no page selector. If the video belongs to a UGC collection, the same prompt also offers the entire collection. Direct collection links continue to ask for confirmation before downloading the collection.

Live episode progress keeps the season-wide completed, already-present, failed, and remaining counts above the current episode and stage. A single episode's stream estimate is labeled separately. Merge progress does not show a download speed of zero, and internal worker logs and terminal color sequences are excluded from the progress display.

Before each Bilibili episode download, the bot checks the output filesystem's available space against the selected stream sizes plus temporary mux output. It checks actual input sizes again before mux and preserves a 256 MiB margin for task state and sidecars through publication. The worker monitor stops further writes if that margin is exhausted. These checks do not reserve space, and other applications, unknown stream sizes, or quotas can still cause writes to fail. Disk-space failures pause the group and retain completed media. If the queue cannot save the paused state, the bot reports that separately and retries after space is freed; Resume appears only after the paused state is durably saved.

Shared executable launch failures also pause the group for operator repair. Missing-mode plan sizes and selected streams cover only episodes without compatible existing media, while the full episode inventory remains available. Private publication receipts are stored in task-specific directories and removed after completed or cancelled queue states are durably saved. Failed, partial, and interrupted groups keep their recovery receipts; startup retries any unfinished terminal cleanup.

The final summary distinguishes completed, failed, skipped, and unstarted episodes. Partially completed groups remain in the active queue with **Retry failed episodes**, **Episodes**, and **Failure details** actions. Episode pages also support retrying a single unfinished episode. If all episodes are verified but final bookkeeping fails, both the terminal message and queue expose **Resume finalization**. Resume and retry preserve successful episodes only after checking their media identity and published content hashes; a changed or missing output is downloaded again. Older saved attempts retain their original restart behavior.

Group planning probes episode streams with at most two concurrent requests and an independent timeout per episode. A temporarily unavailable episode does not stop the remaining probes. Execution refreshes the play plan and checks the confirmed format, resolution, codec, and exact stream size before downloading; a newly available or changed stream requires updated plan confirmation. If the season inventory or configured media or artifact requirements change, the group also pauses for plan confirmation. These requirements include danmaku formats, NFO output, and sidecar retention. Accepting the updated plan reconciles saved episode states with the approved inventory; completed outputs remain reusable only when their media identity and requirements still match. Durable recovery receipts include confirmed stream requirements, even when queue receipt persistence was interrupted. Failed-only and single-episode retry scopes follow the selected media identities through renumbering and never expand to newly added episodes.

Resuming an interrupted episode also checks for media already published before its queue receipt was saved, including for all-episode selections with NFO disabled. Publication recovery keeps a small internal receipt in the bot's private control directory, independently of optional user-facing metadata. Each stable media identity has one latest receipt per logical queue task, output root, and selected collection directory; republishing within that scope replaces it. Recovery checks the stored task identity, requirements, bound output paths, collection directory scope, and content hashes before reusing media. An All task does not use another task's receipt or the shared media index as proof that its requested new copy was published. The same video can retain independent recovery receipts in separate tasks and collections; collection recovery does not trust older unscoped receipts or queue paths belonging to another collection. Missing selections still use the shared index to skip verified existing media.

Collection plans retain the reviewed output directory identity until execution and pass it into each child publication. The mover binds destination parents to that object through rename, so replacing the directory pauses the group even after initial validation. An initially absent directory is atomically created by the task, and later episodes carry that created object's identity. Legacy collection plans and an externally created directory after a plan reviewed it as absent require updated plan confirmation; valid episode receipts remain eligible for recovery after confirmation. Normal child-file changes do not replace the directory identity. Before automatically retrying a child, verified copied or durable publication receipts are recovered so retryable cleanup errors do not create duplicate copies; changed media still redownloads. If parent final hashing or persistence fails after episode verification, the task and summary report partial completion or interruption and retain the verified outputs for resume.

Recovery does not require a saved episode-start event. Fresh All jobs keep their requested keep-both behavior. Group completion and final queue hashing compare every published output with its original verified content hash; changed content fails completion, while unchanged content can be rematerialized. Collection-directory checks retain the initially selected object identity. Timed media probes snapshot only the candidate identities and paths needed by the episode, release the shared update lock before probing, and publication-index updates have a bounded wait.

Bilibili 合集每轮执行只发送一条入队主消息和每个所选视频的一条状态消息；合集详情、进度、处理和最终结果编辑已有消息，下载完成后还会等待已发布文件校验。已存在且通过核验的视频显示跳过下载状态；取消时不为尚未开始的视频补发消息。通过 `/queue` 恢复或手动重试会开启新一轮，保留旧轮消息并创建新轮消息；网络和文件提供器的内部重试不会另开一轮。

Bilibili 的文件描述符输出保留 MP4 索引（`moov`）在文件末尾，不启用 `faststart`。FFmpeg 的 `faststart` 第二遍搬移会重新打开输出；`fd:` 重新打开后共享文件偏移，可导致媒体数据被覆盖，即使命令返回成功。完整下载后的文件可正常本地播放。此前因此损坏的文件不会自动恢复；若原始音视频流已清理，需要重新下载，完成记录中的 SHA-256 一致只能证明文件未变化，不能证明内容可解码。

每次 Bilibili 或 YouTube 媒体下载完成后，bot 会通过 FFmpeg 从头到尾解码全部音视频，检查解码完成及实际媒体输出；只有通过后才发布文件并标记任务完成。Bilibili 合并输出在检查通过前保持私有，原始音视频流也会保留。解码失败、超时或检查期间文件内容变化都会使任务失败并保留下载材料供修复，覆盖下载不会提前替换旧文件。检查期间会显示已解码时长；长视频会增加相应的检查时间。纯字幕、弹幕或封面下载无需音视频解码检查。

## 运行

```sh
cargo run -- config.toml
```

发送示例：

```text
https://www.bilibili.com/video/BV...
Title https://www.bilibili.com/video/BV...
https://www.bilibili.com/bangumi/play/ss...
https://www.bilibili.tv/en/play/...
https://youtu.be/...
/pdf https://example.com/article
https://mp.weixin.qq.com/s?...
https://m.bilibili.com/opus/1206098216310800386?share_source=COPY
/help
/queue
/queue history
/bbdown login web
/bbdown login tv
/bbdown login access-key
/bbdown status
```

本地重放一条 Telegram 文本、不走真实 Telegram API：

```sh
cargo run -- --replay-message config.toml "https://youtu.be/..."
```

`--replay-message` 不会模拟 Telegram 的选择按钮。Bilibili BV/AV 视频链接（包括带 `?p=N` 的链接）以及 `ss/md` 系列入口都需要在 bot 对话中完成选择；系列重放可使用具体 `ep` 链接。

## macOS 自启动

用户级 LaunchAgent 可以让 bot 在当前用户的 launchd session 里自动启动和保活。先查看只输出路径和签名信息的部署计划，再显式安装：

```sh
scripts/launch_agent.sh plan
scripts/launch_agent.sh install
```

正式二进制安装到 `~/.local/lib/telegram-video-downloader/bin/telegram-video-downloader`，
不再从 Cargo 的 `target` 或共享 `build-dir` 启动。安装命令隔离构建、签名并验证暂存产物，
停服备份后原子安装；普通 `cargo build`、`cargo test` 不部署。
已有 LaunchAgent 的配置、工作目录、日志和环境保持原位。
媒体目录里的队列、完成记录、锁及发布恢复数据也是有意的架构设计，不能当作 Cargo 缓存移动或清理。
安装、验证和回滚步骤见 [macOS 部署与签名](docs/macos-bot-signing.md)。

常用操作：

```sh
scripts/launch_agent.sh status
scripts/launch_agent.sh restart
scripts/launch_agent.sh logs
scripts/launch_agent.sh uninstall
```

脚本默认使用：

- label：`io.github.telegram-local-downloader.bot`
- config：沿用已有 plist；首次安装使用 `./config.toml`
- binary：`~/.local/lib/telegram-video-downloader/bin/telegram-video-downloader`
- logs：沿用已有 plist；首次安装使用 `~/Library/Logs/Telegram-Video-Downloader/`
- launchd domain：`gui/$(id -u)`（当前登录的图形会话）

未设置 `BOT_DOMAIN` 时，`install` 和 `uninstall` 会清理旧版本留下的 `user/$(id -u)` 服务；`status` 和 `restart` 会在新服务尚未安装时回退到该旧服务。显式设置 `BOT_DOMAIN` 会保持该自定义 domain，不触发兼容迁移。

首次安装可以指定配置和 label，例如：

```sh
BOT_LABEL=com.example.telegram-downloader BOT_CONFIG=/path/to/config.toml scripts/launch_agent.sh install
```

部署已经构建的产物时，`--binary` 仅指定输入文件；脚本复制并签名暂存副本，不会修改该输入：

```sh
scripts/launch_agent.sh deploy --no-build --binary /path/to/staged/release/telegram-video-downloader --converter-binary /path/to/staged/release/flac-alac-converter
```

## 验证

The independent [native FLAC/WAV-to-ALAC converter](crates/flac-alac-converter/README.md)
has its own JSON Lines API, typed process client and real-codec E2E suite. Automatic
Music imports use its isolated worker for FLAC and PCM WAV uploads, retaining the original in
iCloud Drive and importing the verified local ALAC. Workspace checks on macOS require
`flac` and `pkg-config` (`brew install flac pkg-config`).

Completed Music imports clean their private download and conversion staging after
checking the uploaded original and independent Music copy. Cleanup retries survive
restart; incomplete, failed and cancelled tasks retain their files. See the
[Music automation guide](docs/macos-music-automation.md) for the safety boundaries.

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo build --locked -p flac-alac-converter
FLAC_ALAC_TEST_CONVERTER="$PWD/target/debug/flac-alac-converter" cargo test --locked --workspace --all-targets
scripts/test_launch_agent.sh
python3 -B scripts/test_macos_service.py
uv run ruff format --check
uv run ruff check
uv run python -m unittest discover -s tests
```

安装了支持 `fd:`、libx264 和 AAC 的 FFmpeg 时，可以显式运行真实合并回归测试。测试生成临时音视频，执行完整 Bilibili 合并与原始流清理，比较合并前后的音视频包 SHA-256，并完整解码输出：

```sh
cargo test bilibili_fd_mux_preserves_streams_and_decodes_with_real_ffmpeg -- --ignored
cargo test missing_season_probe_uses_actual_video_and_audio_streams -- --ignored
```
