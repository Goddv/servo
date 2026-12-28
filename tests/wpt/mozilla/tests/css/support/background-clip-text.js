// The same contents for the test, which clips a green background to the text of `.clip`,
// and for its reference, where that text is green.
const cases = [
  // Fonts, sizes and styles.
  ["0 0", `<div class="clip">Plain words, small</div>`],
  ["0 30", `<div class="clip" style="font: italic bold 33.3px serif; padding: 0 5px">Bold italic</div>`],
  ["0 80", `<div class="clip" style="font-size: 90px; line-height: 1">Large</div>`],
  ["0 180", `<div class="clip" style="width: 200px; text-align: justify; letter-spacing: 1px">Several words that wrap onto lines and are justified</div>`],
  // Descendants of every kind.
  ["250 0", `<div class="clip">In <b>an <i>inline</i></b> box, <span style="display: inline-block; margin: 0 5px">atomic</span></div>`],
  ["250 30", `<div class="clip" style="width: 200px"><span style="float: right">float</span>beside</div>`],
  ["250 60", `<div class="clip" style="display: flex; gap: 20px"><span>flex</span><span style="position: relative; top: 5px">relative</span></div>`],
  ["250 90", `<div class="clip" style="padding: 10px">text <span style="display: inline-block; transform: rotate(20deg) scale(1.2)">turned</span></div>`],
  ["250 140", `<div class="clip" style="padding: 5px"><span style="visibility: hidden">hidden <span style="visibility: visible">shown</span></span></div>`],
  // Clips on the text.
  ["250 180", `<div class="clip" style="width: 120px; overflow: hidden; white-space: nowrap; text-overflow: ellipsis">With an ellipsis at the end</div>`],
  ["250 210", `<div class="clip"><div style="width: 55px; height: 15px; overflow: hidden; white-space: nowrap">Cut off text</div></div>`],
  ["250 240", `<div class="clip scroll" style="width: 120px; height: 45px; overflow: auto; scrollbar-width: none">First line<br>second line<br>third line<br>fourth line</div>`],
  // Lines and directions.
  ["0 300", `<div class="clip" style="text-decoration: underline">Underlined</div>`],
  ["0 330", `<div class="clip" style="text-decoration: line-through double 2px">Crossed out</div>`],
  ["0 360", `<div class="clip" style="writing-mode: vertical-rl; height: 150px">Down 縦書き</div>`],
  ["50 360", `<div class="clip" style="writing-mode: sideways-lr; height: 150px">Sideways</div>`],
  ["100 360", `<div class="clip" dir="rtl" style="width: 120px">שלום right</div>`],
  // Transforms on the element.
  ["250 300", `<div class="clip" style="transform: translate(10.25px, 3.5px)">Moved</div>`],
  ["250 340", `<div class="clip" style="transform: scale(2); transform-origin: 0 0">Scaled</div>`],
  // A part of the element, and positions off the pixel grid.
  ["450 300.4", `<div class="clip" style="border-radius: 20px; padding: 3px">Rounded</div>`],
  ["450 340", `<div>One <span class="clip">inline part</span> only</div>`],
  ["450 380", `<div class="clip" style="height: 12px">Taller than its box</div>`],
];
for (const [position, html] of cases) {
  const [left, top] = position.split(" ");
  const element = document.createElement("div");
  element.style.left = left + "px";
  element.style.top = top + "px";
  element.innerHTML = html;
  page.append(element);
}
// In the reference, the box has to cut off the text as the background does.
if (getComputedStyle(document.querySelector(".clip")).backgroundClip != "text")
  page.lastChild.firstChild.style.clipPath = "inset(0)";
document.querySelector(".scroll").scrollTop = 24;
