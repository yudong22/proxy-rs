/**
 * 会话页底部输入区的高度预算：footer 变矮多少，时间线就该长多少。
 *
 * ## 为什么这条断言值得存在
 *
 * `#session-footer` 是 `flex-shrink: 0` 的固定块，`#session-timeline-scroll` 是
 * 同一条 flex 列里唯一能伸缩的成员 —— 也就是说这俩是 1:1 的跷跷板：footer 多
 * 声明 1px，对话区就少 1px。这条关系没有任何视觉信号（页面照样"看着正常"），
 * 所以它只会在用户抱怨"对话区好窄"时被发现。这里把两个数都钉住：
 *
 *   · footer 的 offsetHeight 锁成一个精确值 —— 谁再往里加 padding / gap，
 *     必须同时改这个数字（并说明换来了什么），高度预算才不能偷偷膨胀。
 *   · 时间线的 clientHeight 卡一个下限 —— 它同时证明"footer 减掉的那 16px
 *     确实到了对话区"，而不是被别的地方吃掉了。
 *
 * 另外两条属于"别为了变矮而变矮"的护栏：
 *
 *   · 输入框必须仍然可聚焦、可输入。把 footer 压扁最省事的办法是把输入框
 *     变窄/变矮，那样第一行文字就会被裁掉，而截图上不一定看得出来。
 *   · `.sess-input-field` 的 `min-height` 必须还是 28px。13px × 1.5 = 19.5px
 *     行高 + 2+6 内边距 = 27.5px，28 已经是"不被裁切"的地板；再往下压省出来的
 *     每一像素都是用文字被裁换来的。
 *
 * ## 视口
 *
 * 高度预算只在"窗口高度固定"时才有意义，所以这里显式设 1600×900（产品的主
 * 目标尺寸），并在结束时清掉 override —— 否则后面量布局的场景会在一个被本
 * 场景改过的视口上跑。1280×800 顺手量一次：它更矮，是老基线的 431px，若哪天
 * 有人只按大屏调，这里会先红。
 */

/** 底部输入区的目标高度（1600×900 实测）。改 footer 的任何 padding/gap 都要同步这里。 */
const EXPECTED_FOOTER_HEIGHT = 116;

/** 时间线在 1600×900 下的下限。改前 531，改后 563；560 给字体度量留 3px 余量。 */
const MIN_TIMELINE_1600 = 560;

/** 时间线在 1280×800 下的下限。改前 431，改后 463；只防大幅回退，不追精确值。 */
const MIN_TIMELINE_1280 = 455;

/** 聚焦后要敲进去的文字；同时也是"输入框真的收下了字符"的证据。 */
const TYPED = 'composer-smoke';

const VIEWPORTS = [
  { width: 1600, height: 900, minTimeline: MIN_TIMELINE_1600 },
  { width: 1280, height: 800, minTimeline: MIN_TIMELINE_1280 },
];

/**
 * 一次几何读取。返回的都是"用户能看到的高度"，不是声明值：
 * offsetHeight 含内边距与边框，clientHeight 是内容盒 —— 这正是 footer 吃掉的
 * 和对话区拿到的两个数。
 */
const MEASURE = `(() => {
  const footer = document.querySelector('#session-footer');
  const scroll = document.querySelector('#session-timeline-scroll');
  const tab = document.querySelector('#tab-sessions');
  const field = document.querySelector('#sess-input-field');
  const card = document.querySelector('.sess-input-card');
  const status = document.querySelector('.sess-status-bar');
  const pane = document.querySelector('#session-pane');
  return {
    footerHeight: footer ? footer.offsetHeight : null,
    timelineHeight: scroll ? scroll.clientHeight : null,
    // 死白回收：会话页自己的 tab 面板底部内边距必须归零，否则时间线下方会再
    // 空出一条 16px 的槽（改前实测 #session-pane 底边距视口 31px）。
    tabPaddingBottom: tab ? getComputedStyle(tab).paddingBottom : null,
    paneBottomGap: pane ? Math.round(window.innerHeight - pane.getBoundingClientRect().bottom) : null,
    fieldMinHeight: field ? getComputedStyle(field).minHeight : null,
    // 地板以下的证据：内容盒必须容得下一行 19.5px 的文字，否则 min-height
    // 已经不是"够用"而是"刚好卡住"。
    fieldClientHeight: field ? field.clientHeight : null,
    fieldScrollHeight: field ? field.scrollHeight : null,
    fieldLineHeight: field ? parseFloat(getComputedStyle(field).lineHeight) || 0 : 0,
    statusHeight: status ? Math.round(status.getBoundingClientRect().height * 10) / 10 : null,
    cardPadding: card ? getComputedStyle(card).padding : null,
    viewport: [window.innerWidth, window.innerHeight],
    paneVisible: pane ? !pane.hidden : false,
    timelineEntries: document.querySelectorAll('#session-timeline .sess-turn').length,
  };
})()`;

/**
 * 断言底部输入区变矮之后，对话区确实变大、且输入框没被压坏。
 *
 * 需要 `ctx.send`（CDP）与 `ctx.check(label, actual, expected)`。给了
 * `ctx.origin` 就自己导航一次（和 `scenarios-overview.mjs` 一样），否则用当前
 * 文档 —— 这样它既能跟随 `checkSessions` 的顺序跑，也能独立跑。
 */
export async function checkComposerLayout(ctx) {
  const { send, check, origin } = ctx;
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

  try {
    if (origin) {
      await send('Page.navigate', { url: `${origin}/index.html` });
      await sleep(1600);
    }
    await send('Runtime.evaluate', { expression: `window.switchTab('sessions')` });
    await sleep(500);
    // 会话详情是按需加载的：先点一行，footer / 时间线才存在。
    await send('Runtime.evaluate', {
      expression: `document.querySelector('#sessions-rows .sess-row')?.click()`,
    });
    await sleep(600);

    const measured = [];
    for (const vp of VIEWPORTS) {
      await send('Emulation.setDeviceMetricsOverride', {
        width: vp.width, height: vp.height, deviceScaleFactor: 1, mobile: false,
      });
      await sleep(250);
      const r = await send('Runtime.evaluate', { returnByValue: true, expression: MEASURE });
      const m = r.result.value;
      measured.push(m);

      const tag = `${vp.width}×${vp.height}`;
      // 原始数字先打出来：断言只报 pass/fail，而"这次到底量到多少"是排错时
      // 第一个要看的东西。
      console.log(`  composer @${tag}: footer ${m.footerHeight}px · timeline ${m.timelineHeight}px · status ${m.statusHeight}px · tab pad-bottom ${m.tabPaddingBottom}`);

      check(`${tag}: the composer footer keeps its ${EXPECTED_FOOTER_HEIGHT}px budget`, m.footerHeight, EXPECTED_FOOTER_HEIGHT);
      check(`${tag}: the timeline gained the footer's pixels (>= ${vp.minTimeline}px)`, m.timelineHeight >= vp.minTimeline, true);
      // 输入框的地板：min-height 不许被当成"变矮的手段"压掉。
      check(`${tag}: the input field keeps its 28px min-height`, m.fieldMinHeight, '28px');
      check(`${tag}: the input field is tall enough for one line of text`, m.fieldClientHeight >= m.fieldLineHeight, true);
    }

    // 只在主目标尺寸上量"死白回收"这一项：它是全局面板间距的属性，与窗口高度无关。
    const main = measured[0];
    check('1600×900: the sessions pane sheds its 16px dead band', main.tabPaddingBottom, '0px');
    // 改前 pane 底边距视口 31px；现在的 15px 是 `.logs-panel` 自己的 14px + 1px 边框
    // （日志页共用，故意不动）。这条把"没再叠一层 tab 内边距"钉住。
    check('1600×900: the pane does not float above the viewport bottom', main.paneBottomGap, 15);
    check('1600×900: the transcript is on screen', main.paneVisible, true);
    check('1600×900: the fixture transcript rendered', main.timelineEntries, 2);

    // ── 输入框还能用吗 ──
    // 走 CDP 的 insertText（真实输入管线），而不是直接赋值 `value` —— 后者连
    // 一个只读的输入框都能"通过"。
    await send('Runtime.evaluate', { expression: `document.querySelector('#sess-input-field').focus()` });
    const focused = await send('Runtime.evaluate', {
      returnByValue: true,
      expression: `document.activeElement ? document.activeElement.id : ''`,
    });
    check('clicking the composer focuses the input', focused.result.value, 'sess-input-field');

    await send('Input.insertText', { text: TYPED });
    await sleep(120);
    const typed = await send('Runtime.evaluate', {
      returnByValue: true,
      expression: `(() => {
        const f = document.querySelector('#sess-input-field');
        return { value: f.value, caretAtEnd: f.selectionStart === f.value.length };
      })()`,
    });
    check('the composer accepts typed text', typed.result.value.value, TYPED);
    check('the caret is where the text ended', typed.result.value.caretAtEnd, true);

    // 清干净：后面的场景（空状态等）不该看到这个场景留下的草稿。
    await send('Runtime.evaluate', {
      expression: `(() => { const f = document.querySelector('#sess-input-field'); f.value = ''; f.blur(); })()`,
    });
  } finally {
    // override 是页面级状态，留着会让后面量布局的场景在一个错误的视口上跑。
    await send('Emulation.clearDeviceMetricsOverride').catch(() => {});
  }
}
