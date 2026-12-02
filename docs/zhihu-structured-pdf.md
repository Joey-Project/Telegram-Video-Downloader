# 从知乎正文导出生成 PDF

工具接收本地导出文件，用 Chrome 离线排版。它可以保留标题、作者、正文、链接、列表、表格、代码和随导出提供的图片。

## 知乎++ Markdown

打开回答或专栏文章，从「更多选项 → 导出文章 → 复制 Markdown」把内容保存为 UTF-8 文本。在项目目录中运行以下命令，将示例 URL 换成原链接。

```bash
uv run --locked python -m scripts.zhihu_document_pdf \
  --markdown answer.md \
  --url 'https://www.zhihu.com/question/123/answer/456' \
  --output-dir ./pdf \
  --chrome '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome'
```

该 Markdown 导出没有来源 ID 或时间，工具使用 `--url` 标注来源。导出中的图片只有链接。另有图片文件时，可通过 `--image-assets images.json` 提供图片字节，格式与下方 `images` 对象相同。缺少图片时，PDF 保留占位说明，命令会报告缺图数量。纯图片正文至少需要提供一张图片才能生成 PDF。

## 结构化 JSON

能提供完整正文 HTML 的导出工具可直接生成 UTF-8 JSON，再将上述命令的 `--markdown answer.md` 替换为 `--input answer.json`。JSON 的 `source_url` 必须与 `--url` 指向同一篇文章或同一条回答。

```json
{
  "version": 1,
  "source_url": "https://www.zhihu.com/question/123/answer/456",
  "title": "问题标题",
  "author": "作者名",
  "published_at": "2026-12-02T12:00:00+08:00",
  "updated_at": "2026-12-02T13:00:00+08:00",
  "body_html": "<p>在这里填入完整正文。</p>",
  "images": {}
}
```

`author`、两个时间字段和 `images` 均可省略。`images` 的键是正文中图片的原始 `src` 或 `data-src` 等地址，值是 JPEG、PNG、WebP、GIF 或 AVIF 文件字节的 Base64 编码。每份输入文件最大 64 MiB。

## 补齐公开配图

知乎++ fork 的「导出为 JSON」保留原始图片地址。两种输入都可以加 `--fetch-public-images`，在打印前从知乎公开图片 CDN 补齐缺图。图片请求使用普通 HTTPS，无需登录。已随输入提供的图片优先使用，无法取得的图片仍会标出。Chromium 只接收准备好的图片字节，打印过程离线运行。

工具使用独立的 Chromium 实例，正文仅保留格式化和链接所需的 HTML，页面脚本和外部资源加载均被禁用。自动 URL 捕获仍由 Bot 的 `/pdf` 处理。网页返回访问限制时，可先在有权阅读的客户端导出，再运行本工具。
