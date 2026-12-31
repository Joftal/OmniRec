# OmniRec 官网

访问 [OmniRec 官网](https://joftal.github.io/OmniRec/site/)，或用现代浏览器直接打开 [index.html](index.html)。网站只需本目录内的静态资源，不依赖 Tauri、开发服务器或外部 CDN。

- `site.js` 和 `site.css` 管理导航、滚动、平台详情与获取窗口。
- `recorder.js` 和 `recorder.css` 管理演示机。画面是照片，录制状态、时长、波形、弹幕与媒体库是本页示例，不会访问直播平台、账号或录制文件。
- 正式发布安装包时请更新获取窗口的说明和链接。

## GitHub Pages 部署

向 `main` 推送 `website/` 目录的变更时，[Pages 工作流](../.github/workflows/deploy-changelog.yml) 会重新生成整个站点。发布新版本时也会保留官网。更新日志、`changelog.json` 和 `latest.json` 保持在站点根目录，官网由 [生成脚本](../scripts/ci/generate-changelog-site.mjs) 复制到 `site/`。新增脚本、样式或字体时，请同步更新 `publishWebsite` 中的文件列表。

## 素材来源

- OmniRec 图形标志来自 `assets/icons/common/svg/omnirec-mark.svg`。平台标志从 `src/assets/platforms/` 缩小后转为 WebP，商标归各权利人所有。
- Inter 拉丁字形来自 [Fontsource Inter Variable 5.2.8](https://www.npmjs.com/package/@fontsource-variable/inter/v/5.2.8)，见 [SIL OFL 1.1](Inter-LICENSE.txt)。
- 演示照片按 [Unsplash License](https://unsplash.com/license) 使用，缩小后转为 WebP。原图为[冰川湖](https://images.unsplash.com/photo-1493246507139-91e8fad9978e)、[东京塔](https://images.unsplash.com/photo-1513407030348-c983a97b98d8)、[音乐现场](https://images.unsplash.com/photo-1506157786151-b8491531f063)和[雪山星空](https://images.unsplash.com/photo-1519681393784-d120267933ba)。
