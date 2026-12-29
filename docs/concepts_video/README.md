# The concepts video

This directory is the project of the video that explains the concepts of Peppy. The quickstart page of the docs shows the video. [HyperFrames](https://github.com/heygen-com/hyperframes) renders it: each composition is an HTML page with CSS and an animation timeline, and a headless Chrome renders it frame by frame to an MP4 file.

The directory is a project of its own. The build of the docs site reads one file of it: `upload.json`, which names the video that the quickstart page shows.

## Build the video

The build needs [pixi](https://pixi.sh) and Linux on x86_64 or on arm64. HyperFrames has no Chrome for Linux on arm64: on such a machine, the build uses the browser that the variable `HYPERFRAMES_BROWSER_PATH` names, or the headless shell of Chromium that Playwright installs, or the Chromium of the machine. It prints which one. When `footage.json` lists footage, it also needs the `WALDO_R2_*` variables of the section [The footage](#the-footage).

```sh
pixi run build
```

The command does the full build with no step by hand:

1. It installs the pinned tools.
2. It gets the footage that the machine does not have, and refuses a file whose hash does not agree with `footage.json`.
3. It makes the voice of each sentence of the transcript, and the music.
4. It compiles the compositions, lints them and renders the video.

HyperFrames refuses to run the voice from a cache folder that another account can change, or that is below such a folder. When the checkout is in a folder that the group can write to, set `HYPERFRAMES_CACHE_DIR` to a private folder outside it (`chmod 700`).

The command writes these files into `build/`:

| File | Use |
|---|---|
| `concepts_video.mp4` | The video, with 3840 x 2160 pixels and 60 frames in one second. Upload it to YouTube |
| `concepts_video.en.srt` | The captions. Upload them with the video |
| `concepts_video.chapters.txt` | One chapter for each segment. Paste it into the description of the video on YouTube, which makes the chapters from it |

When a machine has a working GPU, the build uses it for Chrome rendering and hardware H.264 encoding; on a machine with no GPU, it falls back automatically to the software renderer of Chrome and `libx264`. Pass `--cpu` to force software rendering and CPU encoding. It scales the count of render workers to the processors and memory of the machine so the render uses all available processors. Each worker draws frames that follow each other, because two browsers draw a letter with small differences, which blink when the workers take turns.

Build the video that you upload with `pixi run build --cpu`. A GPU draws the colours of a fade with larger rounding errors than the software renderer, so a colour goes back and forth during the fade.

Upload the video to the channel of Peppy, in [YouTube Studio](https://studio.youtube.com/channel/UCQzSqGbMBfHIKmuYo1KMAKw). Upload the captions with it: YouTube also makes captions from the voice with speech recognition, and these captions spell some names wrongly, for example Peppy. In the step "Video elements" of the upload, select "Add subtitles", then "Upload file" and "With timing", and select `build/concepts_video.en.srt`. The text of each caption comes from the transcript, and its time comes from the voice of its sentence, so the captions need no speech recognition.

YouTube gives each upload a new link. After an upload, record it:

```sh
pixi run record-upload <link>
```

The command writes `upload.json`: the id of the video, which the quickstart page reads, and the hash of the content of the transcript. The content of the transcript is the transcript without the sources of its segments: what the video says and what it shows. `pixi run test` fails when `upload.json` does not hold the hash of the content of the transcript. Thus a change of what the video says or shows needs a new build and a new upload.

`pixi run build <part id>` builds the video of one part only, into `build/<part id>.mp4`. A part is one segment, or `splash`: the splash screen with the first segment after it. The video of a segment has no splash screen.

The page of the video has 1920 x 1080 pixels, and its timeline has 30 frames in one second. The build renders two pixels across each pixel of the page and two frames for each frame of the timeline.

To look at a change sooner, `pixi run build --preview` renders a preview: a file with the pixels of the page and the frames of the timeline, so it draws one eighth of the pixels of the video. It writes `build/concepts_video.preview.mp4`, and `pixi run build <part id> --preview` writes `build/<part id>.preview.mp4`. A preview has the sound of the video.

## The files

| Path | Content |
|---|---|
| `transcript.toml` | The transcript: the only source of the voice, of the captions and of each text that the video shows |
| `voice_durations.json` | The duration of the voice of each sentence. The build writes it |
| `upload.json` | The video on YouTube, and the hash of the content of the transcript that it shows. `pixi run record-upload` writes it |
| `compositions/` | The composition of each segment, the composition of the splash screen (`splash.html.j2`) and the root composition, as Jinja templates, with the parts that they share (`_parts.html.j2`), the icons (`_icons.html.j2`) and the animation functions (`motion.js`) |
| `styles/` | The look that all the compositions share |
| `assets/` | The fonts, the pictures, and the clips of the robot (`assets/openarm/`), each with its licence |
| `footage.json` | The list of the footage: the name, the SHA-256 and the key of each file |
| `pins.toml`, `pixi.toml`, `pixi.lock`, `package.json`, `package-lock.json` | The version of each tool and file that the build gets |
| `tools/` | The commands |
| `tests/` | The tests of the commands, and the project test |

## The transcript

`transcript.toml` has one `[[segment]]` for each segment of the video. A segment holds:

- `chapter`: the title of its chapter.
- `act`: the id of its act, for a segment that is in an act.
- `[[segment.source]]`: each section of `docs/src/content/docs` that the segment rests on, with the SHA-256 of the text of the section when the segment was read against it. A section is the text below one heading, up to the next heading of any level, with the text of the snippet files that it shows. The title of a page names the text before its first heading.
- `[[segment.voice]]`: the sentences of the voice, in order. Each one has an `id`, which its composition uses to time its animation. `introduces` names the concept that the sentence explains.
- `[segment.screen]`: each text that its composition shows.

A text between two backticks is a technical name: a command, a flag, a file name or a name of an API. In a technical name, a word in angle brackets is a placeholder.

`[[act]]` is one act: a group of segments that follow each other and answer one question. An act holds its `id`, its `title`, its `question` and its `concepts`: the words that the act teaches, in the order of the voice. Exactly one sentence of the act introduces each concept, and the sentence says its name. The screen shows an act as a part of the video, with its number. The first segment and the last segment are in no act: the first one shows the three acts, and the last one says what the viewer gets from each one.

`[splash]` is the splash screen, which shows before the first segment with the music and with no voice. `seconds` is its duration, and `[splash.screen]` holds each text that its composition shows. The splash screen names no section of the docs, so its texts hold no technical name. A transcript with no `[splash]` gives a video with no splash screen.

## The project test

`pixi run test` runs the tests of the commands and the project test (`tests/test_project.py`), which holds the files of the project to each other. The project test fails in these cases:

- A sentence of the voice has more than 25 words, which is the limit that ASD-STE100 gives for a descriptive sentence.
- `voice_durations.json` does not agree with the sentences of the transcript.
- `upload.json` does not hold the hash of the content of the transcript.
- A composition shows a text that is not in the transcript, does not show a text of its segment or of the splash screen, or names a footage file that is not in `footage.json`.
- The video is longer than 10 minutes and 30 seconds.

The test compares text, counts and hashes only. It calls no model, and it does not read the docs pages.

When a sentence of the voice changes, run `pixi run build`: it makes the new voice and writes `voice_durations.json`. Commit this file with the transcript.

## The check against the docs

```sh
pixi run docs-check
```

The command names each segment that does not agree with the sections of the docs that it names:

- A source names a section that does not exist.
- The text of a section is not the text that the transcript records.
- A technical name of the segment is not in the sections that the segment names. For a command, each flag and each run of the other words must be in a section. For a code block, each name must be in a section, but for the words of the language and the names that the block gives in `example_names`.

The check compares text and hashes only. It calls no model.

When the text of a section changed, read the segment against the section and correct the transcript if necessary. Then run `pixi run record-sections`: the command writes in `transcript.toml` the hash of the present text of each section. A person also checks each change of the transcript against the other rules of ASD-STE100.

The check is not a part of `pixi run test`, and a change of a docs page starts no check of the video. The prepare stage of a release runs the check, on the docs that the release ships (`scripts/functions/release_docs_gate.py`):

1. The release gives the check the docs pages of the last release (`--baseline`). A section that has the text of the last release is not a changed section, because the last release read the segment against this text.
2. For each segment that the check names, Claude reads the segment against its sections. It corrects the transcript where the segment states what the docs no longer state.
3. When the sections that changed leave the video correct, the release continues and changes no file.
4. When the transcript changed, or when the release changed the docs, the release stops and opens one pull request with the changes of the docs and of the video. In this pull request, the transcript records the present text of each section.
5. When the pull request changes what the video says or shows, a comment on the pull request gives the reviewer the steps: build the video, upload it, and record the upload. The job `concepts-video` fails on the pull request until `upload.json` holds the new upload.

## The compositions

`compositions/<segment id>.html.j2` is the composition of one segment. The compile step turns it into plain HTML for HyperFrames, in `build/`. A composition holds the layout and the animation, and no text of its own:

- Each text comes from the transcript: `{{ screen.<key> }}` for a text of the segment, `{{ labels.<key> }}` for a word that several compositions show, and `{{ chapter }}`. The filter `rich` puts each technical name of a text in a `<code>` element, `plain` takes the backticks out, and `code` gives a colour to the names and the strings of a line of code.
- Each time comes from the voice: `at.<sentence id>.start` and `at.<sentence id>.end`, in seconds from the start of the segment. `duration` is the duration of the segment.
- The splash screen has no voice. The time of each of its parts comes from the music: `bells` holds the time of each bell note of the start of the music, in seconds.
- `footage("<name>")` gives the path of a footage file of `footage.json`.
- `acts` holds the acts of the video with their chapters, and `act` is the act of the segment.
- `progress` and `shelf` hold what the two bars of the frame show: the place of the segment in the video, and the concepts that the voice introduced before it and during it.

### The look

The video has the look of [peppy.bot](https://peppy.bot): its light page, its three fonts, its thin rules and square corners, its prompt, its node graph, and its robot. Orange marks the one thing to look at.

- The bar at the top shows the acts, and a line shows how far the video is in the act. The bar at the bottom has one square for each concept. A square fills when the voice introduces its concept.
- A node is a disc with its name below. Its colour is the colour of its kind: blue for a camera or a recorder, purple for a brain or a controller, orange for an arm. Grey is a node that is off. A mock has a dashed border.
- Dashes that move show what goes from one part to another, and an orange square on a link is one message.
- A file is a panel with its name in a band. A command is in a prompt, which types it.
- The robot is on an orange deck when it is real, and on a deck of dashed lines when it is simulated.
- An icon has even lines and a light tint of its own colour. An icon with `_large` in its name has thinner lines, for a large size. One thing has one icon in all the compositions, and the icon has the name of that thing. The icons are [Phosphor](https://phosphoricons.com) icons in the duotone style, and the three robots are drawings of this project in the same style.

`_parts.html.j2` draws these parts, and `Motion` (`motion.js`) moves them. Each composition puts its scenes in `stage`, which draws the eyebrow and the two bars, and starts its script with `start_timeline`. In the first chapter of an act, these two parts also give the scene that opens the act.

`assets/openarm/` holds the clips and the pictures of the robot, so a build of the video draws no 3D model. They come from the 3D scene of the landing page. To draw them again, for example after a change of that scene, give a checkout of the repository of the landing page:

```sh
pixi run arm-media <folder>
```

### The structure of the video

The video tells the viewer what it explains before it explains it, and it gives the reason for each concept:

- The first segment says why a robot needs a framework, then shows the three acts.
- The first chapter of an act starts with a scene of its own: the title of the act, its question, and its chapters.
- Each chapter of an act has the same order. First the problem that the concept solves. Then the concept, with one diagram. Last, what the viewer gets, with the comparison with ROS 2 when the chapter has one.
- The last segment shows the three acts again, with what the viewer gets from each one, then the two commands of a first run.

A scene has one headline of a few words and one diagram. The headline says what the voice says at that time, so a viewer who reads the headlines only follows the video.

### The rules of a composition

- One look for one thing in all the segments. Use the parts of `_parts.html.j2`, and add a part there when two compositions need it.
- A headline shows from the start of its scene, on one line when the diagram has the full width.
- A part that comes in stays at rest for 1.5 seconds or more before it goes out, and a text stays for the time that the viewer needs to read it.
- A part comes in at a place only when the part that was there is gone. `Motion.scene` shows a scene between two times, and `Motion.replace` shows one part at the place of another one.
- The id of each element starts with the id of the segment, because HyperFrames puts all the compositions on one page.
- A frame is a function of the time of the timeline only: no clock, and no random value without a seed. Place each tween at a time from `at`.
- An element comes in with a function of `Motion` or with `gsap.fromTo`, so it is not visible before its time.
- The smallest text is 28 px, and each part stays 96 px or more from the left and right sides of the frame and 40 px or more from the two bars.
- A size is in pixels of the page, which has 1920 x 1080 pixels. The video has two pixels across each pixel of the page.
- A link is a path in a drawing (`art`), and it stops a few pixels before the parts that it joins.
- A clip starts and ends in its segment. The compile step refuses a clip that ends after its composition, because HyperFrames cuts it with no message.

### The layout check

```sh
pixi run layout [segment id]
```

The command opens each composition, or the one that it names, in the pinned Chrome. At some times of each sentence of the voice, it reads the place of each box and of each text that the page shows. It fails when it finds one of these faults (`tools/layout_rules.py`):

- A part is outside the margins of the frame.
- A part goes out of the box that it is in, or nearly touches one border of that box.
- The content of a box is nearer to its right side than to its left side, or much nearer to its bottom than to its top.
- Two parts overlap.

In a composition, `data-layout="free"` takes a part out of the check: a decoration, a picture of the robot, or a message that moves on a link. `data-layout="over"` says that a part is over other parts on purpose, as a chip that marks the chosen option. Run the command after each change of a composition, then look at the pictures of the next section: the check reads no drawing, so it does not see a link that crosses a part.

### The motion check

```sh
pixi run motion [segment id]
```

The command opens each composition, or the one that it names, in the pinned Chrome. At each frame of the segment, it reads how much each box and each text shows, and its place. It reads the parts that the layout check reads. It fails when it finds one of these faults (`tools/motion_rules.py`):

- A part comes in and goes out again before the viewer can see it: it is at rest for less than 1.5 seconds. A part is at rest in a frame when it shows and is the same in the next frame.
- A text goes out before the viewer can read it: it is at rest for less than 0.28 seconds for each of its words, which is the pace of the voice.
- Two parts overlap while the two show, at rest or in motion, as a scene that comes in over the scene before it.
- A part goes out, and the same thing comes back at its place in less than 0.75 seconds, so it blinks. A headline, a panel or a node that two scenes show at one place needs a scene of its own, which stays during the two.
- A robot shows no picture or two pictures in one frame, where a clip takes the place of a still. The shadow of the robot lets the page through, so two pictures give a darker shadow, which blinks.

Run the command after each change of a composition and after each change of the voice, because the times of a composition come from the voice. The check does not read the speed of a part: look at the video of the segment for that.

### The pictures of a composition

To look at a composition while you write it:

```sh
pixi run snapshot <part id> <times>
```

The command compiles the video of one part and writes one PNG file for each time, for example `pixi run snapshot opening 0,12,28` or `pixi run snapshot splash 0.5,2,3.9`.

`pixi run lint` compiles all the compositions and runs the lint of HyperFrames on them. Each error and each warning of the lint is a fault, but for the warning about the number of lines of a compiled composition: a compiled composition is the output of a template, with the texts of the transcript in it.

## The splash screen and the chapters

The video starts with the splash screen. The first segment starts at its end, so each time of the captions and of the chapters includes its duration. YouTube makes chapters only from a list that starts at `0:00`. Thus the first chapter of `concepts_video.chapters.txt` starts at `0:00`, and the splash screen is in it.

## The music

The music is an ambient bed below the voice. It is a calculation (`tools/music.py`), with no recording, no model and no licence: slow chords of a soft pad on a bass note, and a few bell notes with an echo. Its duration is its only input, and the same duration always gives the same samples. The build writes it for the duration of the video, and the repository holds no music file.

The root composition plays the music at a level that changes with the time (`tools/mix.py`):

- While the splash screen shows, the music is at the level of its file, which is near the level of the voice.
- Before the first sentence, the music goes 14 dB down. It stays at this level below the voice.
- After the last sentence, the music goes out until the end of the video.

To change the music, change the chords, the phrases or the levels in `tools/music.py`, run `pixi run build splash --preview`, and listen to `build/splash.preview.mp4`.

## The footage

The footage of the robots and of the simulators is a recording, so no command can make it again. The bucket `concepts-video-assets` of Cloudflare R2 holds it, and the repository holds no footage file. The key of each file contains its SHA-256, so the content at a key never changes.

The build and the command below reach the bucket with three variables of the environment: `WALDO_R2_JURISDICTION_ENDPOINT`, `WALDO_R2_ACCESS_KEY_ID` and `WALDO_R2_SECRET_ACCESS_KEY`. The bucket has no public address.

To add a footage file:

```sh
pixi run add-footage <file>
```

The command uploads the file to the bucket and writes its entry in `footage.json`. The name of the file has lower-case letters, digits and `_` only, for example `opening_two_arms.mp4`. Commit `footage.json`. The original recordings of the camera are not in the bucket: the team keeps them in its own archive.

## The pinned tools

The build gets each tool that changes the result at a pinned version, from its source. The repository does not hold the tools.

| Tool | Pinned in |
|---|---|
| Node.js, FFmpeg, Python, and the Python packages that make the voice and the music | `pixi.toml` and `pixi.lock` |
| HyperFrames, GSAP, Puppeteer for the layout check and the motion check, and three.js for `pixi run arm-media` | `package.json` and `package-lock.json` |
| The Chrome that renders | `pins.toml`. HyperFrames gets the Chrome of its version, and the build refuses another one. Linux on arm64 has no pinned Chrome |
| Kokoro-82M, the model of the voice | `pins.toml`, with the SHA-256 of each file |

The fonts are in `assets/fonts`, each with its licence. The build keeps each file that it gets in `.cache/`, and reads no other file of the machine. HyperFrames sends no usage data.

HyperFrames finds a program by its name only in a folder outside the project, and the pixi environment is inside the project. Thus `tools/hyperframes.py` gives HyperFrames the path of the Python, of the FFmpeg and of the FFprobe of the pixi environment. Without these paths, HyperFrames runs the FFmpeg of the machine.

A new build gives the same video until a person changes a version. To change one, change it in its file, run `pixi run build`, and look at the result.

## The checks of CI

CI does not build the video. When a file of this directory changes, the job `concepts-video` of the workflow `Tests` runs `pixi run test` and `pixi run lint`, with no voice model, no Chrome and no footage. The tests calculate some music, which needs no file and no model. The layout check and the motion check need Chrome and the voice, so a person runs them.

The prepare stage of the workflow `Parallel release` runs the check against the docs.
