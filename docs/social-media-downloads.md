# 社交媒体下载与原文件回复

在 Bot 的所有者私聊中直接发送链接。Instagram 支持帖子和轮播、Reel、单条 Story、指向单条媒体的 Highlight 分享链接，以及用 https://www.instagram.com/USERNAME/ 取得头像。X 支持包含视频的 x.com 和 twitter.com 帖子。Bot 将下载到的文件以 Telegram 文档回复原消息。图片不做 Telegram 照片压缩。X 的视频和音频在需要时使用 FFmpeg 封装到同一个文件。

也可直接发送 Instagram App 生成的 `/share/…`、`/share/p/…` 或 `/share/reel/…` 链接。Mac 会先解析到帖子或 Reel 的正规地址，再按该内容类型下载和归档。分享链接若要求登录才能解析，请发送帖子或 Reel 的直接链接。重试发送已归档的文件时可复用原任务记录。

预览卡缺少主图或头像、或者整张卡无法生成时，Bot 仍回复原文件，并为已完成的任务附上一份 `instagram-preview.log`。日志记录失败阶段和错误类别。发送 `/preview <任务 ID>` 可用归档原件重新渲染并单独发送预览卡。任务 ID 可在诊断附件的说明或 `/queue history` 中找到。旧归档的预览文案可能限于文件名和任务记录中可恢复的信息。

发送 `/story https://www.instagram.com/USERNAME/` 可下载该账号当前可见的所有活跃 Story，适合没有单条分享链接的情况。Bot 会用 Mac 上配置的 Instagram 会话读取该账号的 Story，并将原文件和每条 Story 的预览卡回复到这条指令。每次最多处理 100 条，超限会报错。直接发送主页链接仍会下载头像。

## Mac 配置

- 将 Telegram 的 allowed_chat_ids 配置为一个私聊用户 ID，allow_all_chats 设为 false。
- 配置 [tools] 中的 yt_dlp 和 gallery_dl。Instagram 使用 gallery-dl 1.32.21 验证过的浏览器 Cookie 读取和提取能力。LaunchAgent 可使用这两个工具及 FFmpeg 的绝对路径。
- Instagram 会话从 ~/.config/telegram-video-downloader/instagram-profiles.json 读取。文件权限为 0600，父目录为 0700。配置 primary 和可选 fallback 各自的 cookies_from_browser，值的格式为 chrome:/absolute/path/to/Chrome/Profile。使用独立浏览器目录完成登录。Bot 优先使用 primary。遇到账号访问或登录问题时试 fallback。用户端限流会直接报告。
- 回传复用当前 Bot 的 token，以及 ~/.config/telegram-video-downloader/mtproto.json 中的应用凭据和固定安装目录中的私有 Music Python Runtime。参见 [运行时安装](macos-music-automation.md)。Music 自动导入开关可以保持关闭。Cloudflare 接收原始 Telegram 更新，下载和发送文件均在 Mac 执行。
- 上传最多使用 4000 个 512 KiB 分片，即 2,097,152,000 字节，约 2 GB。超过上限时仍可在 Mac 取用原文件。见 [Telegram 文件上传文档](https://core.telegram.org/api/files)。

## Instagram 登录备份与恢复

启用会话辅助运行时后，下载失败时 Bot 会检查对应的 Chrome profile。队列错误会注明本机会话缺失或过期、Instagram 明确要求重新登录，或本机无法验证会话。普通提取器异常仍以原错误为准。确认登录问题且暂存目录为空时，Bot 会先用对应账号的备份副本重试一次，再应用现有的备用账号策略。

备份或检查请使用装有 `gallery-dl` 的 Python 3.10 或更新版本。通过 uv 安装 `gallery-dl` 的 Mac 通常可以运行以下命令。其他安装方式可以在 `[tools]` 配置 `instagram_session_python`。`status` 和 `check-backup` 检查本机能否读取尚未过期的会话，服务端可用性可用下面的模拟提取验证。

```sh
ig_python="$HOME/.local/share/uv/tools/gallery-dl/bin/python"
"$ig_python" scripts/instagram_session.py status primary
"$ig_python" scripts/instagram_session.py backup primary
"$ig_python" scripts/instagram_session.py check-backup primary
```

副账号使用 `fallback`。备份保存在 `~/.config/telegram-video-downloader/instagram-cookie-backups/`，目录权限为 `0700`、快照为 `0400`。快照沿用 Chrome 的 Cookie 存储格式，恢复时使用同一台 Mac 的钥匙串。自动恢复要求快照与当前配置的 Chrome profile 匹配。旧快照仍可手动验证，登录成功后可用新脚本生成带有 profile 绑定的快照。Instagram 已撤销或已过期的会话需要重新登录。

手动验证从备份恢复时，可以用同一个脚本模拟提取。实际下载时去掉 `--simulate` 并指定要保存到的目录。恢复和验证都从只读备份创建临时副本，完成后清理副本。

```sh
"$ig_python" scripts/instagram_session.py restore primary \
  'https://www.instagram.com/p/SHORTCODE/' --directory "$PWD" \
  --range 1-9 --filename '{num:0>3}.{extension}' --simulate
```

## 存储和重试

可在生产配置的 `[downloads]` 中指定独立的 Instagram 和 X 归档目录：

```toml
[downloads]
social_archive_dir = "~/Pictures/.telegram-video-downloader-social"
```

配置后，附件和预览放入该目录下以任务 ID 命名的子目录，下载暂存放入其中的 `.staging`，完成记录写入任务队列历史。父目录需已存在，归档目录由当前服务用户独占。迁移已有归档需要等任务结束并停止 Bot。应先备份归档、暂存和队列索引，再移动附件和发送回执，把旧完成记录归入原队列的历史目录，更新其媒体路径，以及队列索引中的记录路径。

采用默认下载设置时，完整原始文件发布到所选下载位置下的 `.telegram-video-downloader-social/TASK_ID`，下载失败或中断的片段留在媒体库根目录的 `.telegram-video-downloader-social-staging`。

新下载的 Instagram 帖子和 Story 以附件组回复，每组最多 10 个，预览卡也计入这个上限。原媒体保留帖子顺序、格式和字节。新下载的帖子用可取得的用户名、发布时间、帖子短码及序号命名。Story 使用各条的发布时间和媒体 ID，文件格式和字节保持原样。上传失败时，可从 /queue 重试，同一 Bot 上的任务会复用已经验证的文件及已确认的发送回执。已归档的任务继续沿用归档时的发送方式、文件名和回执。超过上传上限的文件会留在 Mac，其余文件会继续发送。File Manager 的 Video staging 清理目前只处理它能识别的常规视频任务。

Instagram 帖子的高清归档卡将发布者和头像放在主图上方，在主图下完整展开帖文，保留原有换行和段落。每条 Story 生成独立的 9:16 归档卡，保留完整画面，上沿以白色文字叠加用户名、时间和音乐信息。顶部白色进度条表示这一条在本次归档中的位置。发布时间按来源的绝对时间显示为 `YYYY-MM-DD HH:mm:ss UTC`，Story 使用自己的发布时间，缺失时省略。来源提供音乐标题与艺人时，卡片会显示这两个字段。提取器提供独立媒体配字时，对应图片后的预览卡也会保留该配字。预览优先生成 HEIC，编码不可用时使用高质量 JPEG，作为可保存的图像文件放在回复里，也保存在任务的 .instagram-previews 子目录中。若 Bot 在渲染 Story 预览时中断，从 /queue 重试可直接发送已校验的原件，即使 Story 已过期。

下载 Instagram 轮播帖子时，Bot 使用随程序附带的 gallery-dl 提取器扩展，按媒体 ID 保留每个轮播子项的原生配字。有独立配字的图片或视频会在原件后附上一张对应的卡片。整帖正文仍显示在帖子预览中。仅有无障碍描述的子项沿用普通原件回复。此扩展支持 gallery-dl 1.32.21 的 PyPI 安装包和 GitHub 标签源码，其他版本沿用普通下载。

帖子预览优先使用 Instagram 随帖子提供的作者头像，取不到时再按用户名查询。头像只在生成卡片时临时保存。

卡片使用项目环境中已安装的 Playwright 离线渲染。首次配置可在项目目录运行 `uv sync --locked --no-dev`。
