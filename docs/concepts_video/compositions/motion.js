/* The animation functions that the compositions share.

   Each function adds tweens to the paused timeline of a composition, at a
   time in seconds from the start of its segment. A frame of the video is a
   function of the time of the timeline only: no function reads a clock or a
   random value, and each tween states the value from which it starts. */
window.Motion = (function () {
  const FRAME_SECONDS = 1 / 30;
  const LEAVE_SECONDS = 0.25;
  /* The space between the end of a scene and the sentence that comes next. */
  const CUT_SECONDS = 0.08;
  /* The length of one dash and one space of a link, and how far the dashes go in one second. */
  const DASH = 32;
  const FLOW_SPEED = 64;

  /* The time at a share of a sentence of the voice: 0 is its start, 1 its end. */
  function within(sentence, share) {
    return sentence.start + (sentence.end - sentence.start) * share;
  }

  /* The time at which a scene ends for the sentence that comes next. */
  function before(sentence) {
    return sentence.start - CUT_SECONDS;
  }

  /* Move a part from the values `from` to the values `to`. */
  function move(tl, target, from, to, at, duration, ease) {
    tl.fromTo(target, from, { ...to, duration, ease: ease || "power3.inOut", immediateRender: false }, at);
  }

  /* Bring a part in. It is not visible before `at`. */
  function enter(tl, target, at, options) {
    const { from, duration, stagger, ease } = { from: { y: 36 }, duration: 0.6, stagger: 0, ease: "expo.out", ...options };
    const rest = Object.fromEntries(Object.keys(from).map((key) => [key, key.startsWith("scale") ? 1 : 0]));
    const origin = "scale" in from ? { transformOrigin: "50% 50%" } : {};
    tl.fromTo(target, { ...from, ...origin }, { ...rest, duration, stagger, ease }, at);
    tl.fromTo(target, { opacity: 0 }, { opacity: 1, duration: 0.15, stagger, ease: "none" }, at);
  }

  /* Bring in a node, a square or a chip, which grows at its place. */
  function pop(tl, target, at, stagger) {
    enter(tl, target, at, { from: { scale: 0.6 }, duration: 0.45, ease: "back.out(1.7)", stagger: stagger || 0 });
  }

  function leave(tl, target, end) {
    tl.fromTo(target, { opacity: 1 }, { opacity: 0, duration: LEAVE_SECONDS, ease: "power2.in", immediateRender: false }, end - LEAVE_SECONDS);
  }

  /* Show one part at the place of another, which leaves first. */
  function replace(tl, old, next, at, options) {
    leave(tl, old, at);
    enter(tl, next, at, options);
  }

  /* Show a scene from `start` to `end`. Without `end`, it stays until the end of the chapter. */
  function scene(tl, target, start, end) {
    gsap.set(target, { opacity: 0 });
    tl.set(target, { opacity: 1 }, start);
    if (end !== undefined) leave(tl, target, end);
  }

  /* Switch a part on or off in one frame. */
  function swap(tl, target, isShown, at) {
    tl.set(target, { opacity: isShown ? 1 : 0 }, at);
  }

  /* Show the picture `before` until a clip starts, and the picture `after` when
     the clip ends. The shadow of the robot is translucent: with a picture and
     the clip in one frame, it shows two times and is darker for that frame.
     Each change is thus between two frames of the video, where no rounding of
     a time puts it in another frame than the start or the end of the clip. */
  function clip(tl, before, after, start, seconds) {
    const change = (time) => (Math.round(time / FRAME_SECONDS) - 0.25) * FRAME_SECONDS;
    if (before) tl.set(before, { opacity: 0 }, change(start));
    if (!after) return;
    gsap.set(after, { opacity: 0 });
    tl.set(after, { opacity: 1 }, change(start + seconds));
  }

  /* Type the text of a prompt, one letter at a time. */
  function type(tl, prompt, at, seconds) {
    const text = `${prompt}-text`;
    const letters = document.querySelector(text).textContent.length;
    tl.fromTo(text, { clipPath: "inset(0 100% 0 0)" }, { clipPath: "inset(0 0% 0 0)", duration: seconds, ease: `steps(${letters})` }, at);
  }

  /* Press the button of a prompt. */
  function press(tl, prompt, at) {
    const middle = { transformOrigin: "50% 50%" };
    tl.fromTo(`${prompt}-button`, { scale: 1, ...middle }, { scale: 0.82, duration: 0.09, ease: "power2.out", yoyo: true, repeat: 1, immediateRender: false }, at);
  }

  /* Bring in a link, whose dashes go from its start to its end until `end`. */
  function flow(tl, target, at, end) {
    const dashes = Math.ceil(((end - at) * FLOW_SPEED) / DASH);
    tl.fromTo(target, { opacity: 0 }, { opacity: 1, duration: 0.2, ease: "none" }, at);
    tl.fromTo(target, { strokeDashoffset: dashes * DASH }, { strokeDashoffset: 0, duration: end - at, ease: "none", autoRound: false }, at);
  }

  /* Send a message `count` times from the point `from` to the point `to`. Each
     point is the middle of the message, as `[x, y]`. */
  function send(tl, target, from, to, start, seconds, count) {
    const HALF = 17;
    const place = ([x, y]) => ({ x: x - HALF, y: y - HALF });
    gsap.set(target, { opacity: 0 });
    for (let trip = 0; trip < (count || 1); trip += 1) {
      const at = start + trip * (seconds + 0.12);
      tl.set(target, { opacity: 1 }, at);
      move(tl, target, place(from), place(to), at, seconds, "power1.inOut");
      tl.set(target, { opacity: 0 }, at + seconds);
    }
  }

  /* The scene that opens an act: its title, its question and its chapters. */
  function opener(tl, id, end, chapters) {
    scene(tl, `${id}-act`, 0, end);
    enter(tl, `${id}-act-number`, 0.05, { from: { x: -30 } });
    enter(tl, `${id}-act-title`, 0.15, { from: { y: 60 } });
    enter(tl, `${id}-act-question`, 0.4);
    enter(tl, Array.from({ length: chapters }, (_, index) => `${id}-act-chapter-${index + 1}`), 0.5, { from: { x: 90 }, stagger: 0.12 });
  }

  /* The frame of each chapter: its name comes in at `named`, the line of the
     bar at the top grows from the share `progress.start` to the share
     `progress.end`, and the square of each concept fills when the voice
     introduces it. `introductions` holds `[square, time]` of each one. */
  function chapter(tl, id, progress, named, introductions) {
    enter(tl, `${id}-eyebrow`, named, { from: { x: -30 } });
    if (progress.start === 0 && progress.place > 1) {
      tl.fromTo(`${id}-chapter-${progress.place - 1}`, { scaleX: 1, transformOrigin: "100% 50%" }, { scaleX: 0, duration: 0.3, ease: "power2.in" }, 0);
    }
    tl.fromTo(`${id}-chapter-${progress.place}`, { scaleX: progress.start, transformOrigin: "0% 50%" }, { scaleX: progress.end, duration: 0.5, ease: "power2.out" }, 0.25);
    introductions.forEach(function ([square, at]) {
      const middle = { transformOrigin: "50% 50%" };
      tl.fromTo(`${id}-shelf-${square}`, { opacity: 0, scale: 0, ...middle }, { opacity: 1, scale: 1, duration: 0.5, ease: "back.out(2.5)" }, at);
      enter(tl, `${id}-shelf-name-${square}`, at + 0.1, { from: { x: -20 } });
    });
  }

  return { within, before, move, enter, pop, leave, replace, scene, swap, clip, type, press, flow, send, opener, chapter };
})();
