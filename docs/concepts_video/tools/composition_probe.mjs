/* What the probes of the compositions share: the parts that a page shows,
   and the page of one composition in the pinned Chrome. */
import puppeteer from "puppeteer-core";

export const FRAME_SECONDS = 1 / 30;

/* The parts that the stage of the composition shows. This function runs in
   the page. A box is an element with a border or a fill, or a picture. A text
   has the number of its words. The look of a part is the same for two parts
   that show the same thing. `data-layout="free"` takes an element and what
   it holds out of the result, and `data-layout="over"` marks them as parts
   that are over other parts on purpose. */
export function readParts(id) {
  const alphaOf = function (colour) {
    if (colour === "transparent") return 0;
    const values = colour.match(/[\d.]+/g).map(Number);
    return values.length === 4 ? values[3] : 1;
  };
  const nameOf = function (element) {
    if (element.id) return "#" + element.id;
    const classes = Array.from(element.classList).join(".");
    const owner = element.closest("[id]");
    return (owner ? "#" + owner.id + " " : "") + element.tagName.toLowerCase() + (classes ? "." + classes : "");
  };
  const SIDES = ["Left", "Top", "Right", "Bottom"];
  /* The share of the height of a line of text above its capital letters,
     and the share below its base line, for the fonts of the video. */
  const LETTERS_TOP_SHARE = 0.2;
  const LETTERS_BOTTOM_SHARE = 0.18;
  const parts = [];
  const visit = function (element, path, opacityAround, layoutAround) {
    if (element instanceof SVGElement) return;
    const style = getComputedStyle(element);
    if (style.display === "none" || style.visibility === "hidden") return;
    const opacity = opacityAround * Number(style.opacity);
    const layout = element.dataset.layout || layoutAround;
    if (opacity < 0.05 || layout === "free") return;
    const rect = element.getBoundingClientRect();
    const borders = SIDES.map((side) => (alphaOf(style["border" + side + "Color"]) > 0.05 ? parseFloat(style["border" + side + "Width"]) : 0));
    const record = (kind, box, border, look, words) =>
      parts.push({ name: nameOf(element), kind, left: box.left, top: box.top, right: box.right, bottom: box.bottom, border, path, isOver: layout === "over", opacity, look, words: words || 0 });
    // A border on one side only is a line between two parts, and not a box.
    const hasBorder = borders.every((width) => width > 0);
    const hasFill = alphaOf(style.backgroundColor) > 0.05 || style.backgroundImage !== "none";
    if (rect.width > 0 && rect.height > 0 && (hasBorder || hasFill || element.tagName === "IMG")) {
      const inside = element.innerHTML.replace(/ (id|style)="[^"]*"/g, "");
      record("box", rect, borders, [style.borderColor, style.borderStyle, style.background, element.getAttribute("src"), inside].join(" "));
    }
    const lines = [];
    element.childNodes.forEach(function (child) {
      if (child.nodeType !== Node.TEXT_NODE || child.textContent.trim() === "") return;
      const range = document.createRange();
      range.selectNodeContents(child);
      lines.push(...range.getClientRects());
    });
    if (lines.length > 0) {
      // The box of a line of text is higher than its letters: the letters
      // start below its top and end above its bottom.
      record(
        "text",
        {
          left: Math.min(...lines.map((line) => line.left)),
          top: Math.min(...lines.map((line) => line.top + line.height * LETTERS_TOP_SHARE)),
          right: Math.max(...lines.map((line) => line.right)),
          bottom: Math.max(...lines.map((line) => line.bottom - line.height * LETTERS_BOTTOM_SHARE)),
        },
        [0, 0, 0, 0],
        [style.color, element.innerText].join(" "),
        // The words of the text, with the words of the names that it holds.
        element.innerText.split(/\s+/).filter((word) => /[\p{L}\p{N}]/u.test(word)).length,
      );
    }
    Array.from(element.children).forEach((child, index) => visit(child, path.concat(index), opacity, layout));
  };
  // The stage is the full frame, so it is not a part.
  Array.from(document.getElementById(id + "-stage").children).forEach((child, index) => visit(child, [index], 1, ""));
  return parts;
}

/* Put the timeline of the composition at a time. This function runs in the page. */
export function seek(id, time) {
  window.__timelines[id].seek(time, false);
}

/* Start Chrome with its software renderer, as the render of the video does.
   On a machine that gives Chrome no sandbox, the start fails: the script
   then starts Chrome with no sandbox, as HyperFrames does. The page is a
   file of this project, which this machine serves. */
async function startChrome(chrome) {
  const options = {
    executablePath: chrome,
    args: ["--use-angle=swiftshader", "--enable-unsafe-swiftshader", "--ignore-gpu-blocklist", "--hide-scrollbars"],
  };
  try {
    return await puppeteer.launch(options);
  } catch (error) {
    if (!/No usable sandbox|Running as root without --no-sandbox|Failed to move to new namespace/.test(String(error.message))) throw error;
    return puppeteer.launch({ ...options, args: [...options.args, "--no-sandbox"] });
  }
}

/* Open the page of one composition, with its fonts. The page is the
   composition alone, with its styles and its scripts. The result holds the
   browser, which the caller closes, and the page. */
export async function openComposition(chrome, url) {
  const browser = await startChrome(chrome);
  try {
    const page = await browser.newPage();
    await page.setViewport({ width: 1920, height: 1080 });
    await page.goto(url, { waitUntil: "networkidle0" });
    await page.evaluate(() => document.fonts.ready.then(() => undefined));
    return { browser, page };
  } catch (error) {
    await browser.close();
    throw error;
  }
}
