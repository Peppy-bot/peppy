/* Draws frames of the OpenArm: `node arm_frames.mjs <chrome> <url of arm_page.html> <folder>`.
   The standard input holds a list of shots as JSON. A shot has the name of its
   PNG file and what the scene of the landing page takes: `task`, `seconds`,
   `angle` and `width`. */
import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { text } from "node:stream/consumers";

import { openComposition } from "./composition_probe.mjs";

const PAGES = 4;
const [chrome, url, folder] = process.argv.slice(2);
const shots = JSON.parse(await text(process.stdin));

async function draw(ofThisPage) {
  const { browser, page } = await openComposition(chrome, url);
  try {
    await page.waitForFunction(() => window.frameOf);
    for (const { file, ...shot } of ofThisPage) {
      const address = await page.evaluate((shot) => window.frameOf(shot), shot);
      await writeFile(join(folder, file), Buffer.from(address.split(",")[1], "base64"));
    }
  } finally {
    await browser.close();
  }
}

await Promise.all(Array.from({ length: PAGES }, (_, index) => draw(shots.filter((_, place) => place % PAGES === index))));
