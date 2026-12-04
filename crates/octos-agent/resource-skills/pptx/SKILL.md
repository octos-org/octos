---
name: pptx
description: "制作或修改可编辑 PPTX，尤其适用于沿用既有插画风格、使用已有底图叠加原生文字，以及评审演示文稿的视觉 UX。包含真实分辨率记录和美术验收；普通文案讨论不必启动生图或导出流程。"
---

# 可编辑 PPTX

制作模型负责内容、设计、看图与修复；独立评审会话负责复核实际交付稿。工具负责文件、字体计算、实际渲染、测量和证据整理；工具成功或检查项全绿不等于视觉通过。普通文案、解释或只读检查不自动启动整稿重做。

**强约束高效低轮次流程（还原、视觉复核与返修）：**
1. **先查能力与参数：** 首次先调一次 `doctor`（Linux 下 `ocr.available == false`，切勿调用 `action: "ocr"`，直接使用提供的 OCR JSON）。不确定的参数先调 `{"action":"help","topic":"<action>"}`（支持 `review_sheet`/`source_lines`/`operations`/`cycle`/`patch`/`raster_overlap`/`fit`/`layout_region`）。
2. **一次出稿 + `cycle` 自动附带对照预览：** 先算清坐标（用 `jq`/TSV 或一次 `write_file` 生成完整 spec），一次性跑一次 `cycle`（`width: 1376` 更快更清晰）。`cycle` 会自动生成并在 `model_media` 返回紧凑 JPEG 对照图 `review-overview.jpg`（有 `design` 时自动并排 `[原图 | 渲染图]`，仅 ~150–300 KB），不要再去逐张 `read_file` 3–4 MB 原始 PNG。核对无硬错后即用 `peer_publish` 交接，不要先自修几十轮。
3. **用 `review_sheet` 批量拼图复核（顶层单次 `crop` 已禁用）：** 禁止逐张切图循环。统一用 `action: "review_sheet"` 输出 `.jpg`（自动在 `model_media` 返回）：
   - **多页总览 1 次看完：** `{"action":"review_sheet","output":"work/overview.jpg","columns":2,"items":["delivery/P01-preview.png",...]}`
   - **单页多处局部放大对照 1 次看完：** `{"action":"review_sheet","output":"work/p17-zoom.jpg","items":[{"label":"phone","left":"input/p17/original.png","right":"delivery/P17-preview.png","box":[0.05,0.22,0.48,0.65]}, ...]}`——`box` 用 `0..1` 归一化比例 `[x,y,w,h]` 会自动对齐不同分辨率的原图和渲染图（如 `2752x1536` 与 `1600x900`）。每页最多 **1–2 张 `review_sheet`**。
4. **批量返修与精简 QA 预算：** 同页所有缺陷一次 `patch` + `cycle`（可用 `operations` 打包）修完，不要一轮只调一个文本框。独立 QA 子代理先做 1 张整批多页 `review_sheet` + 机械 `inspect`，仅对真正有视觉疑点的页面各出 1 张局部 `review_sheet`（目标总计 ≤ 20 轮，绝不切几十张零散 PNG）。
5. **三条格式硬约束：** `box` 一律为 `[x, y, width, height]`（**不是** `[x1, y1, x2, y2]`）；`patch`/`cycle` 的 `output` 必须是**新路径**；`canvas.width_px / height_px` 必须与 `width_in / height_in` 比例一致。`source_lines` 的 `ocr` 文件须包含 `{source_sha256, canvas:[w,h], lines}`，否则请先规范化或改传 `additional_lines`。

新环境首次制作时先按 [portable runtime](references/portable-runtime.md) 检查依赖，
调用随包的 `pptx_tool`（`action: doctor`）；具体接口见 [Rust runtime](references/rust-runtime.md)，技能目录来自当前 catalog。
不依赖已有评测目录，不把安装完成称为视觉验收通过。

随包流程使用 Rust `pptx_tool`，无需 Python 或 LibreOffice；这个约定也包括评审 JSON、批量命令和预览的辅助处理。页面与评审数据用现有读写/编辑工具处理，批量数据修订用 `patch`，预览用原生 `build`/`batch`/`render`；不要另写 Python 包装脚本再调用 Rust。若现有操作不足，明确记录具体缺口，不静默增加解释器依赖。历史回合已经使用过 Python 时如实报告；最终一步调用 Rust 不等于全流程未使用 Python。

## 制作与返修必须使用 peer，并落实退出标准

制作、重做或修复 PPTX 成品时，采用“协调主会话＋制作 peer＋独立评审 peer”，Rust 提供 QC 测量与证据校验；用户明确指定其他模式时以用户要求为准。启动前读 [peer 评审与退出](references/peer-review-exit.md)。Octos 必须实际调用 `peer_handoff`，保存真实会话回执并确认制作与评审双方能直接看图；不能以同一模型自评、普通后台脚本或仅写了分工说明冒充 peer。既有两会话运行保留其真实记录，不为改变角色名称中途重启。

制作 peer 独占改稿；评审者查看实际 PPTX 渲染，按证据把缺陷交回同一个 peer。先约定必修项、可选微调、停滞窗口和用户已有预算。必修项关闭且整稿复核通过就交付；连续无实质改善就退出当前修法；真实阻塞或预算耗尽时交回未完成结果。偏好性微调不能无限重开返修。

## 先确定设计路径

- **从文稿新建或重做图文丰富的稿件**：先读 [视觉设计与验收](references/visual-review.md)，把论点转成整页的图形、关系与标签布局，再进入构建。采用 image-first 设计时，有字参考图决定版式，图片层使用上游交付的底图。缺少底图时登记缺失页并继续准备文案和处理已有素材的页面。若用户已授权制作美术素材，由任务指定的生图工具或服务生成并交付底图，按项目要求完成美术验收后再重建该页。按[底图与原生文字](references/paired-workflow.md)放置可编辑内容。生成几个局部插画再塞入固定栏位，不等于完成整页设计。
- **从已有底图制作可编辑页**：将该页提供的底图原样嵌入 PPTX，并在独立图层放置原生文字和所需的可编辑图形。
- **用户明确要求图形、表格也全部可编辑**：选择适合的原生图形／图表实现，同时遵守整页视觉要求。单说“可编辑 PPTX”不自动要求每个像素都矢量化，也保留用户指定的素材来源；说明实际可编辑范围。

用户要求改变信息密度、图文关系或版式时，重新检查整页构图、信息分组与已交付素材；保持旧版位、仅换插图或缩字，不能证明已满足这个修改。两栏本身不是错误，是否适用由本页论点与用户要求决定。

## 保持本任务选定的流程

开始制作时，在项目已有的约定／制作记录中简短记下：内容来源与范围、选定路径、参考设计、可编辑范围、字体与分辨率要求。记录当前产物、尚未完成的步骤和真实阻塞；不另建一套调度或验收框架。开始、恢复任务或接到局部修改时核对这份记录。用户说“继续”、改字体或修一页时，原有范围与流程继续有效；用户明确改变要求时更新相关约定。

底图是可编辑制作的现有输入。从素材清单或页计划定位该页底图，制作和返修都复用同一文件。有字参考图用于核对文案、位置和方向；发现底图与参考不符时核对页号与素材绑定，记录确有的源素材差异。

模型根据任务决定构图、标签位置和修复方式。实现可以调整，但须保持用户选定路径及其可核对的产物关系。分批完成时更新进度，继续处理已获授权的剩余工作；进度汇报不等于任务完成，不逐批重新请求“继续”的许可。

## 常用制作路径

1. 确定内容版本、页数、比例、字体和可编辑范围。最新文稿决定说什么，用户认可的参考决定如何画。固定的是内容与图文关系，不是旧稿的文本框数量、对象 ID 或一句话一个框的切法；在建立排版与验收约束前，先区分需要编辑的文字片段与底图已有的图形符号，保留可核对的内容映射。已记录的约束不能偷偷删除来绕过检查。实际查看参考图；可用时调用 `pptx_tool` 的 `ocr` 获取文本和四角候选，按原文、出现次数和周围图形核对，不能按识别顺序机械配字。OCR 辅助定位，不能替代原文。保留被指定的旧版。
2. 对“无字插画位图＋原生文字”，使用 [native builder](references/native-builder.md)，只编写页面数据。共享字体与构建实现复用一次。独立视觉对象的标签分别定位；不要把多个卡片的标签塞进一个靠空行对齐的文本框。
   遇到倾斜铭牌、斜向文字或透视面，按 [标签几何](references/label-geometry.md) 测量具体标签四角，重建局部文字框及旋转；检查字形与斜边、基线的关系。整个场景面板不能替代局部标签边界，旋转也不等于透视变形。
3. 先从底图确定局部放字区域、方向及同类字号，再用 `pptx_tool` 的 `fit` 定位字形；同类文字声明 `typography_groups` 并使用 `group` 固定共同字号，放不下时看具体冲突，不按每个 OCR 框分别放大或缩小。跨多个图形的文字可用 `split_text` 保留原文映射后拆框。接口见 [字体提案与修订](references/fit-and-revise.md)。实际渲染与测量共用 DeckCraft 字体引擎，不以测量代替看图。
   同组标签已有明确局部 owner 时，用 `layout_region` 一次比较几个共同字号的完整方案；工具联合检查行数、邻接文字和声明的障碍，返回实际 PPTX 预览。底图已有的箭头/运算符可在冻结契约前用 `represent_symbol` 保留原文映射，不能重复叠字或删除原文；文字和数字不适用。见 [语义与区域排版](references/semantic-authoring.md)。
4. 用 `cycle` 一次完成构建、重开、全稿/无字稿 PNG 和检查；批量修正数据用 `patch`，新候选用新目录。有参考设计的页必须声明 `design`；`cycle` 自动为每页生成整页差分与待审区域，不能只挑封面或已知缺陷比较。在现有 review 的 `comparisons` 中逐页记录观察并分类所有标记区域；缺失、过期或未判定不能算通过。未改变的设计/底图/渲染可复用已有证据，勿重新审查无变化的页。用 `crop` 扩展局部，另看 `visual_review_queue` 的完整归属区域与未标记区域；差分与零越界都不能代替看图。无参考的原生页面不虚构参考。接口及旧稿补检见 [Rust runtime](references/rust-runtime.md)。
5. 按 [三项独立核对](references/review-evidence.md) 检查最终 PPTX：原稿与原生文字的完整意思、有字设计与无字底图的图形变化、实际渲染的阅读与标签归属。另按 [视觉验收](references/visual-review.md) 比较整页图文关系、信息密度和全稿节奏。全页检查不局限于检测器标记的对象；密集区域用清晰的上下文裁图。检查结果中的未知项保留为未知，复用未改变部分的有效证据。首个可读 cycle 完成文件/构建检查就发布交接，不先进行完整逐对象视觉自审；完整审查由独立 Reviewer 负责。制作 peer 返修后只自查改动及相邻对象，再发布新候选，按退出标准完成，不要求用户逐轮批准。

Maker 首次发布前只核对构建成功、文件存在与页数，不制作完整 review_pack、不填逐对象验收模板，也不等待“自己满意”。完整首轮视觉审查只由 Reviewer 执行；Maker 可直接查看必要的局部图来实施修复。首次可读的 `cycle` 就把返回值中的 `peer_review_handoff` 数据交给评审主会话；它不是工具名，不要搜索或调用同名工具，也不自动发送通知。Octos 制作 peer 用 `peer_publish` 发布中间成果，协调者用 `peer_gather` 读取并用 `peer_send_input` 派发评审，不能先自修几十轮。该字段绑定实际文件；评审与后续制作复用同一组缺陷 ID，参见 peer 退出规则。

生成新插画属于用户另行指定的美术任务。已有底图的可编辑制作和文字返修直接使用绑定的素材，不调用图像生成或编辑工具处理底图。用户要求箭头、图标或表格也可编辑时，按约定使用原生形状、图表或矢量对象，并说明实际可编辑范围。

## 按需要读取

新任务的 Rust 验收另查“还原一致性”：能读清不等于保留原图的关系。
原图没有、转换后新增的干扰不能解释为可选微调；正常斜字和原有纹理也不能
仅凭接触计数判错。按 [review lifecycle](references/review-lifecycle.md) 填写
绑定原图／底稿／实际渲染的事实，使用局部候选、独立仲裁和现有退出阈值。
工具强制证据和状态，不能保证模型观察必然正确。

| 情况 | 参考 |
|---|---|
| 制作或返修的 peer 分工、验收与停止 | [peer review and exit](references/peer-review-exit.md) |
| 新机器安装、发布包或本地渲染服务 | [portable runtime](references/portable-runtime.md) |
| 首次使用数据构建器、字体提案或自动修订 | [native builder](references/native-builder.md)、[fit and revise](references/fit-and-revise.md) |
| 用户授权并行制作；自己是页面 worker | 主代理：[independent pages](references/independent-pages.md)；worker：[page worker](references/page-worker.md) |
| 多页效率、重复修改、异步渲染 | [efficient production](references/efficient-production.md)、[checked jobs](references/checked-jobs.md) |
| 已有底图、参考图配准和分辨率记录 | [paired workflow](references/paired-workflow.md)、[pipeline pitfalls](references/pipeline-pitfalls.md) |
| 参考风格与图解质量 | [visual review](references/visual-review.md) |
| PPTX 打开失败或跨应用差异 | [PowerPoint compatibility](references/powerpoint-compatibility.md)、[PPTX-first audit](references/pptx-first-audit.md) |
| 错字、漏标签、重复值、归属或布局错误 | [reconstruction repair](references/reconstruction-repair.md)、[text-region audit](references/text-region-audit.md)、[标签级图差与间距](references/label-comparison.md)、[text reinspection](references/text-layout-reinspection.md) |
| 图标/连线上出现疑似 OCR 字符 | [OCR artifact sweep](references/ocr-artifact-sweep.md) |
| 需要可选结构检查或第二意见 | [host checks](references/host-checks.md) |

无需加载所有参考、为每个对象写长报告或重新编写测量框架。技能和脚本不得包含固定稿件的页码、文案、坐标或已知答案；页面数据可以包含当前任务实际确定的内容与坐标。

## 交付要求

协调员在逐页要求中登记用户指定的字形、基线角度和对应原图区域。制作和复审都保留该区域的来源、裁切原点和比例，区分字形本身倾斜与整行旋转；原图中可见但无法辨读的细节单独记录。

参考图重建中遇到重影、小字错位或倾斜标签越界时，制作员和独审员都用[同一区域的三图对照](references/label-comparison.md#compare-a-registered-region)定位问题。把原图、当前候选隐藏原生文字后的渲染、同一候选显示文字的渲染合成一张可读的局部图。独审员在能看到三个区域的回合记录观察，再核对修订后的整页。局部结论只覆盖实际看过的对象。

使用新版 Rust 工具时，先用 `review_pack` 读整页关系，再按 `view_batches` 逐组读原图／底稿／实际 PPTX 的原像素局部图；不把整稿图片一次塞给模型，也不以 OCR 结论替代看图。同时检查工具返回的 `relation_signals`，对测得的倾角／偏移逐项说明缺陷、有意设计或未知；“有意设计”还须引用该信号 `intentional_options` 中的 `support_id`，无依据保留未知；不能用保留左起点解释原图居中关系丢失。用 `review_submit` 绑定验收记录，避免手抄哈希。按 [对象级视觉证据](references/object-visual-review.md) 为每个文字对象记录归属、越界、对齐、方向、字体五项简短观察。工具会把漏检对象、未知判断和过期版本留为未完成；同页发生修改后必须复核最终渲染。修前登记缺陷、预先冻结独立视觉验证路径和局部证据复用见 [review lifecycle](references/review-lifecycle.md)。判断由任务选定模型作出，不隐式改用其他视觉模型。

- 以实际交付 PPTX 为检查对象。调用 `pptx_tool` 的 `inspect` 做限定结构检查；DeckCraft 成功不能证明 PowerPoint 能打开。测试过哪些应用就报告哪些。
- 查看最终实际渲染，核对文字与原文、数字/公式/单位、重复次数、字体、对齐、卡片归属、遮挡和小字。标题统一要求来自用户/风格约定。缺少 owner region 或整张大面板作为 owner，均不能证明局部标签摆放正确。
- 全稿与无字稿从同一母版派生并共享图形层。记录源图、裁图和最终输出尺寸；插值放大称“4K 输出”，不能称原生 4K 生图。上下成对图仍需检查几何与裁切。
- 给出 PPTX、预览、可复现源数据及用户要求的成对图片。说明可编辑范围、字体回退、已做检查与剩余问题。不要以哈希一致、文本框数量或机械检查通过替代美术验收。

复用宿主已有 peer 与退出能力，不另写裁决模型、轮询守护进程或第二套调度器。停滞窗口不是总轮数上限；时间/费用预算是另一项约束，只采用用户或宿主明确给定的值。技能约定、工具证据与内核强制能力分开报告。

For repeated visual repair, use the batch and `review_view` interfaces in [Rust runtime](references/rust-runtime.md) to return source pixels plus measurements together. Keep independent object judgments and final rendered-PPTX review; batching does not approve quality.
