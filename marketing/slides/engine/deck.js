// Reliaburger slides: the whole runtime.
// A click anywhere moves forward. A click on a command copies it and the
// slide stays put. Links, buttons and Gravy never advance the deck either.
(function () {
  "use strict";
  var deck = document.querySelector(".deck");
  var slides = Array.prototype.slice.call(document.querySelectorAll(".slide"));
  var progress = document.querySelector(".progress");
  var toast = document.querySelector(".toast");
  var live = document.querySelector("[aria-live]");
  var current = 0;
  var toastTimer;

  // Slides swipe: forward, the old one leaves to the left and the new one comes
  // from the right; back is the mirror image. A second click in the middle of
  // it finishes the first at once. The movement itself is in deck.css.
  var still = window.matchMedia("(prefers-reduced-motion: reduce)");
  var swipeTimer, burgerTimer;
  function settle() {
    clearTimeout(swipeTimer);
    deck.classList.remove("swipe", "sheet", "backward");
    slides.forEach(function (slide) { slide.classList.remove("leaving"); });
  }
  function show(n, keepHash) {
    var before = current;
    settle(); serve(slides[before]);
    current = Math.max(0, Math.min(slides.length - 1, n));
    var moves = current !== before && !still.matches;
    var old = slides[before], fresh = slides[current];
    slides.forEach(function (slide, i) {
      slide.classList.toggle("current", i === current);
      slide.setAttribute("aria-hidden", i === current ? "false" : "true");
    });
    if (moves) {
      deck.style.setProperty("--way", current > before ? 1 : -1);
      void deck.offsetWidth; // so the same animation can run twice in a row
      old.classList.add("leaving");
      deck.classList.toggle("backward", current < before);
      deck.classList.toggle("sheet", old.classList.contains("dark") !== fresh.classList.contains("dark"));
      deck.classList.add("swipe");
      if (current > before) cook(fresh);
      swipeTimer = setTimeout(settle, 1100);
    }
    progress.style.width = ((current + 1) / slides.length * 100) + "%";
    slides[current].scrollTop = 0;
    if (!keepHash) history.replaceState(null, "", "#" + (current + 1));
  }

  // The end of a demo: every segment of the step bar rides to the plate and lands as a
  // layer (the feedback one as the top lettuce), then the bun drops on top.
  function serve(slide) { // the finished burger, no show
    clearTimeout(burgerTimer);
    var tower = slide.querySelector(".tower");
    if (!tower) return;
    tower.getAnimations({ subtree: true }).forEach(function (a) { a.cancel(); });
    slide.classList.remove("waiting");
    slide.classList.add("eaten");
    slide.querySelectorAll(".pips i").forEach(function (bit) { bit.getAnimations().forEach(function (a) { a.cancel(); }); });
    var layers = tower.querySelectorAll(".filling").length;
    slide.querySelector(".said").textContent = layers + " steps, " + layers + " layers";
  }
  function cook(slide) {
    var tower = slide.querySelector(".tower");
    if (!tower || !tower.animate) return;
    slide.classList.remove("eaten");
    slide.classList.add("waiting");
    slide.querySelector(".said").textContent = "Feedback";
    burgerTimer = setTimeout(function () {
      var bits = slide.querySelectorAll(".pips i");
      var from = Array.prototype.map.call(bits, function (bit) { return bit.getBoundingClientRect(); });
      var layers = Array.prototype.slice.call(tower.children);
      var to = layers.map(function (layer) { return layer.getBoundingClientRect(); });
      var room = slide.getBoundingClientRect(), land = 0;
      slide.classList.remove("waiting");
      if (upright.matches) slide.scrollTo({ top: slide.scrollHeight, behavior: "smooth" }); // a phone: the burger is below
      // The bar is a rail. The segments leave in the order of the steps, the first step
      // first and the top bun last. Each slides along the bar's own line until it is right
      // above the plate; there it turns into its ingredient (a patty flips once) and drops
      // straight down. Nothing crosses the words, and one piece lands at a time.
      var beat = 210, centre = to[0].left + to[0].width / 2, mid = function (r) { return r.left + r.width / 2; };
      var pace = (from.length > 1 ? (mid(from[1]) - mid(from[0])) / beat : 1) * 3; // px a millisecond
      var off = function (n) { return Math.abs(mid(from[n]) - centre) / pace; };
      var queue = from.map(function (box, n) { return n; });
      var start = 420 + Math.max.apply(null, queue.map(off)), gone = {}, clock = start;
      queue.forEach(function (n) { gone[n] = clock = start + n * beat; });
      from.forEach(function (box, n) {
        var bit = bits[n], way = off(n), wait = gone[n] - way;
        bit.style.position = "relative"; bit.style.zIndex = from.length - n; // it passes over the ones still waiting
        bit.animate([{ transform: "none" }, { transform: "translateX(" + (centre - mid(box)) + "px)" }], { duration: Math.max(1, way), delay: wait, fill: "forwards" });
        bit.animate([{ opacity: 0 }, { opacity: 0 }], { duration: 1, delay: gone[n], fill: "forwards" });
      });
      layers.forEach(function (layer, i) {
        var end = to[i], bit = layer.getAttribute("data-bit");
        if (bit === null) { // the buns drop from above
          var wait = 0; // the bottom bun
          layer.animate([
            { transform: "translateY(" + (room.top - end.bottom - 40) + "px)", easing: "cubic-bezier(.5,0,.9,.6)" },
            { transform: "none", offset: 0.62 },
            { transform: "scale(1.05,.84)", offset: 0.74 },
            { transform: "scale(.98,1.04)", offset: 0.87 },
            { transform: "none" }
          ], { duration: 620, delay: wait, fill: "backwards" });
          return;
        }
        var n = queue[+bit], box = from[n], at = gone[n];
        var drop = box.top + box.height / 2 - end.top - end.height / 2;
        var deep = box.top + box.height / 2 - to[0].top; // from the bar to the plate: the longest drop
        // The higher the pile, the shorter the drop and the smaller the flip.
        var full = Math.min(1, -drop / end.width / 2.6), long = Math.max(360, 640 * Math.sqrt(Math.min(1, drop / deep)));
        var face = layer.querySelector(".face"), flat = end.height / end.width;
        var path = [], side = [], disc = [], cover = [], fall = 0.8; // then it squashes and springs back
        for (var k = 0; k <= 40; k++) {
          var t = k / 40, down = Math.min(1, t / fall), grow = Math.min(1, t / 0.22), bump = Math.max(0, (t - fall) / (1 - fall));
          var sx = box.width / end.width * (1 - grow) + grow, sy = box.height / end.height * (1 - grow) + grow;
          if (bump > 0 && bump < 1) { sy = 1 - Math.sin(Math.PI * bump) * 0.2; sx = 1 + Math.sin(Math.PI * bump) * 0.04; }
          path.push({ offset: t, transform: "translateY(" + drop * (1 - down * down) + "px) scale(" + sx + "," + sy + ")" });
          var open = full * Math.sin(Math.PI * Math.max(0, Math.min(1, (t - 0.16) / 0.56))); // 0 edge on, 1 facing us
          var seen = face && open > flat;
          side.push({ offset: t, opacity: seen ? 0 : 1, easing: "step-end" });
          disc.push({ offset: t, opacity: seen ? 1 : 0, easing: "step-end" });
          cover.push({ offset: t, transform: "translateY(-50%) scaleY(" + Math.max(open, flat) + ")" });
        }
        var time = { duration: long, delay: at };
        land = Math.max(land, at + long * fall); // the top bun is the last to land
        layer.animate([{ opacity: 0 }, { opacity: 0 }], { duration: at });
        layer.animate(path, time);
        layer.firstElementChild.animate(side, time);
        if (face) { face.animate(disc, time); face.animate(cover, time); }
        layer.lastElementChild.animate([{ opacity: 1 }, { opacity: 0, offset: 0.12 }, { opacity: 0 }], time);
      });
      // The bun lands: the burger squashes, and the arm gives a little.
      tower.animate([{ transform: "none" }, { transform: "scale(1.04,.92)", offset: 0.25 }, { transform: "scale(.99,1.02)", offset: 0.6 }, { transform: "none" }],
        { duration: 600, delay: land });
      tower.parentNode.animate([{ translate: "0 0" }, { translate: "0 .7em", offset: 0.3 }, { translate: "0 -.15em", offset: 0.7 }, { translate: "0 0" }],
        { duration: 700, delay: land, easing: "ease-out" });
      burgerTimer = setTimeout(function () {
        serve(slide);
      }, land + 750);
    }, 1150); // the swipe is over and the arm has stopped rocking
  }

  function next() { if (current < slides.length - 1) show(current + 1); }
  function back() { if (current > 0) show(current - 1); }

  // Full screen: the F key or the button beside "back". Phones that can't do
  // it (Safari on an iPhone) don't get the button.
  var canFull = !!document.documentElement.requestFullscreen;
  function fullButtons() { return document.querySelectorAll(".full"); }
  function toggleFull() {
    if (!canFull) return;
    if (document.fullscreenElement) document.exitFullscreen();
    else document.documentElement.requestFullscreen();
  }
  function labelFull() {
    var text = document.fullscreenElement ? "exit full screen" : "full screen";
    fullButtons().forEach(function (button) { button.textContent = text; button.hidden = !canFull; });
  }

  // The shortcuts: closed until the "keys" button or the ? key opens them.
  var keysPanel = document.querySelector(".keys-panel");
  function toggleKeys(open) {
    if (!keysPanel) return;
    keysPanel.hidden = open === undefined ? !keysPanel.hidden : !open;
    document.querySelectorAll(".keys").forEach(function (button) { button.setAttribute("aria-expanded", String(!keysPanel.hidden)); });
  }
  if (keysPanel && !canFull) keysPanel.querySelectorAll("[data-full]").forEach(function (row) { row.hidden = true; });
  document.addEventListener("fullscreenchange", labelFull);
  labelFull();

  function say(message) {
    toast.textContent = message;
    toast.classList.add("show");
    clearTimeout(toastTimer);
    toastTimer = setTimeout(function () { toast.classList.remove("show"); }, 1400);
    live.textContent = "";
    setTimeout(function () { live.textContent = message; }, 50);
  }

  // The Clipboard API needs https or localhost; a deck opened from disk falls
  // back to a hidden textarea and the old copy command.
  function copyText(text) {
    if (navigator.clipboard && window.isSecureContext) {
      return navigator.clipboard.writeText(text);
    }
    return new Promise(function (resolve, reject) {
      var area = document.createElement("textarea");
      area.value = text;
      area.setAttribute("readonly", "");
      area.style.cssText = "position:fixed;top:-99px;opacity:0";
      document.body.appendChild(area);
      area.select();
      var ok = false;
      try { ok = document.execCommand("copy"); } catch (e) { ok = false; }
      document.body.removeChild(area);
      if (ok) resolve(); else reject(new Error("copy refused"));
    });
  }

  function copyFrom(button) {
    var hint = button.querySelector(".hint");
    copyText(button.getAttribute("data-copy")).then(function () {
      button.classList.add("copied");
      if (hint) hint.textContent = "copied";
      say("Copied to the clipboard");
      setTimeout(function () {
        button.classList.remove("copied");
        if (hint) hint.textContent = "copy";
      }, 1300);
    }, function () { say("Select the text to copy it"); });
  }

  deck.addEventListener("click", function (event) {
    var target = event.target;
    var copy = target.closest("[data-copy]");
    if (copy) { copyFrom(copy); return; }
    if (target.closest(".full")) { toggleFull(); return; }
    if (target.closest(".back")) { back(); return; }
    if (target.closest(".keys")) { toggleKeys(); return; }
    if (target.closest("a, button, .gravy, .notes, .keys-panel, input, textarea")) return;
    if (String(window.getSelection()) !== "") return;
    next();
  });

  document.addEventListener("keydown", function (event) {
    if (event.metaKey || event.ctrlKey || event.altKey) return;
    var key = event.key;
    if (key === "ArrowRight" || key === "ArrowDown" || key === "PageDown" || key === " " || key === "Enter") { event.preventDefault(); next(); }
    else if (key === "ArrowLeft" || key === "ArrowUp" || key === "PageUp" || key === "Backspace") { event.preventDefault(); back(); }
    else if (key === "Home") show(0);
    else if (key === "End") show(slides.length - 1);
    else if (key === "n" || key === "N") document.body.classList.toggle("show-notes");
    else if (key === "f" || key === "F") {
      toggleFull();
    }
    else if (key === "?") toggleKeys();
    else if (key === "Escape") toggleKeys(false);
  });

  // A swipe moves either way on a touch screen; a tap goes forward.
  var startX = null, startY = 0;
  deck.addEventListener("touchstart", function (event) { startX = event.touches[0].clientX; startY = event.touches[0].clientY; }, { passive: true });
  deck.addEventListener("touchend", function (event) {
    if (startX === null) return;
    var dx = event.changedTouches[0].clientX - startX;
    startX = null;
    if (Math.abs(dx) > 70 && Math.abs(dx) > 2 * Math.abs(event.changedTouches[0].clientY - startY)) (dx > 0 ? back : next)();
  }, { passive: true });

  window.addEventListener("hashchange", function () {
    var n = parseInt(location.hash.slice(1), 10);
    if (n && n - 1 !== current) show(n - 1, true);
  });

  // Two shapes of every slide: 16:9, and half a Mac screen (the deck beside a
  // terminal). The window decides, so Split View switches by itself and the
  // slide number stays. ?view=split or ?view=wide holds one shape, for the PDFs.
  var root = document.documentElement;
  var forced = (/[?&]view=(split|wide)/.exec(location.search) || [])[1];
  var half = window.matchMedia("(min-width: 481px) and (max-aspect-ratio: 131/100)");
  var upright = window.matchMedia("(max-width: 480px) and (max-aspect-ratio: 1/1)");
  var held = document.createElement("style");
  document.head.appendChild(held);
  function hold(view) {
    var box = view === "split" ? [900, 1000, 24] : [1600, 900, 25.6];
    forced = view;
    held.textContent = !view ? "" : "@media screen{.deck.deck.deck{right:auto;bottom:auto;width:" + box[0] + "px;height:" + box[1] + "px;font-size:" + box[2] + "px}}" +
      (view === "split" ? "@page{size:9in 10in}" : "");
  }
  if (forced) hold(forced);

  // A slide with too much on it gets smaller type instead of running off the
  // edge. Sizes are in em, so one measurement holds for every window of a shape.
  // Gravy's picture and bubble count as taken: nothing may sit under them.
  function underGravy(body) {
    var taken = Array.prototype.map.call(body.querySelectorAll(".gravy img, .bubble"), function (el) { return el.getBoundingClientRect(); });
    if (!taken.length) return false;
    var range = document.createRange();
    return Array.prototype.some.call(body.querySelectorAll("p, li, h1, h2, h3, .tags span, .card, .cmds, .qr, .zero, table, .label-box, img.art"), function (el) {
      if (el.closest(".gravy")) return false;
      range.selectNodeContents(el);
      var rects = el.matches("p, li, h1, h2, h3") ? range.getClientRects() : [el.getBoundingClientRect()];
      return Array.prototype.some.call(rects, function (r) {
        return taken.some(function (g) { return r.left < g.right - 8 && r.right > g.left + 8 && r.top < g.bottom - 8 && r.bottom > g.top + 8; });
      });
    });
  }
  function tooFull(body) {
    if (underGravy(body)) return true;
    var room = body.getBoundingClientRect();
    var pad = getComputedStyle(body);
    var foot = room.bottom - parseFloat(pad.paddingBottom);
    var head = room.top + parseFloat(pad.paddingTop) / 2;
    return Array.prototype.some.call(body.querySelectorAll("*"), function (el) {
      if (el.closest(".gravy, .hint") || (el.matches("img.art") && getComputedStyle(el).position === "absolute")) return false;
      var r = el.getBoundingClientRect();
      return r.width && (r.top < head - 1 || r.bottom > foot + 1 || r.right > room.right + 1);
    });
  }
  function fit(some) {
    var phone = !forced && upright.matches;
    root.classList.add("fitting");
    root.classList.toggle("split", forced ? forced === "split" : half.matches);
    some.forEach(function (slide) {
      var body = slide.querySelector(".body");
      var size = 1;
      body.style.fontSize = "";
      if (phone) return; // a phone scrolls
      slide.style.display = "flex";
      while (size > 0.6 && tooFull(body)) {
        size -= 0.04;
        body.style.fontSize = size.toFixed(2) + "em";
      }
      slide.style.display = "";
    });
    void root.offsetHeight; // settle here, so no transition starts when the class goes
    root.classList.remove("fitting");
  }
  // The slide on screen is refitted in the same frame as the new window size;
  // the others follow when the divider stops.
  var fitTimer;
  window.addEventListener("resize", function () {
    settle(); serve(slides[current]); // a new size ends any show: the burger just stands
    fit([slides[current]]);
    clearTimeout(fitTimer);
    fitTimer = setTimeout(function () { fit(slides); }, 120);
  });
  window.addEventListener("load", function () { settle(); fit(slides); });
  fit(slides);

  // Cmd+P always prints 16:9, one slide a page, whatever the window looks like.
  var asked = forced;
  window.addEventListener("beforeprint", function () {
    if (asked) return;
    clearTimeout(fitTimer); settle(); serve(slides[current]); hold("wide"); fit(slides);
  });
  window.addEventListener("afterprint", function () {
    if (asked) return;
    hold(); fit(slides);
  });

  var first = parseInt(location.hash.slice(1), 10);
  slides.forEach(serve);
  current = Math.max(0, Math.min(slides.length - 1, first ? first - 1 : 0));
  show(current, true);
})();
