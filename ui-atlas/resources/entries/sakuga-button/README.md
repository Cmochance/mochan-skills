# Sakuga Button

一个 anime impact frame 风格的按钮：按下时压缩，松开时反白一帧并回弹，同时在周围绘制爆裂、烟雾、晶体碎片和 ドン! 音效字。静态时它仍然是普通按钮。

- 来源：[finktheartist/sakuga-vfx](https://github.com/finktheartist/sakuga-vfx)
- License：MIT，见 [LICENSE.upstream](LICENSE.upstream)
- 当前状态：`candidate`
- 控件形式：Web Component `<sakuga-button>`
- 运行时依赖：无

## 使用

```html
<script src="/mochan-ui-atlas/sakuga-button/button.js"></script>
<sakuga-button>Confirm</sakuga-button>
<sakuga-button variant="secondary">Cancel</sakuga-button>
```

```js
const el = document.querySelector('sakuga-button');
el.addEventListener('click', async () => {
  await save();
  el.done();
});
```

主要 API：

| API | 作用 |
|---|---|
| `variant="secondary"` | 更安静的次级按钮反应 |
| `type="submit"` | 提交所在表单 |
| `disabled` | 禁用 |
| `el.done()` | 在动作成功后显示 check，1.8 秒后消失 |
| `el.done(0)` | check 一直保持到下一次点击 |
| `el.impact()` | 不经过点击直接播放 impact reaction |

## 微调入口

颜色和视觉变量通过 `--sk-*` 覆盖，常用变量包括：

- `--sk-ink`
- `--sk-card`
- `--sk-pri`
- `--sk-acc`

控件本体暴露 `::part(button)`，可用于有限的外观覆盖。

## 已验证

2026-11-28 在本仓库 headless Chromium 冒烟测试覆盖：

- custom element 注册
- shadow root 内存在真实 `<button>`
- click 可以派发
- 390px 宽度下无横向滚动

上游项目自己的测试还覆盖 tap、`done()` check、表单与移动端宽度。

## 未验证 / 限制

- Safari、Firefox、真实手机、screen reader 均未验证。
- 特效 canvas 位于页面顶层，可能飞过 modal 或 sticky header。
- 控件后方的 burst 可能被父级 `overflow: hidden` 裁切。
- `prefers-reduced-motion` 会关闭绘制特效，但弹簧和状态变化仍保留。

## 适用场景

适合 playful consumer UI、营销页、作品集、demo、游戏化界面。不适合密集企业表单或要求严肃中性视觉风格的界面。

## 上游记录

当前拷贝自 upstream commit：

`c3dabb173928a3ad2372183103caf2e6f50953d0`

如要更新，先对比 upstream diff，再同步 `src/button.js`、`meta.json` 的 commit 和本 README 的限制说明。
