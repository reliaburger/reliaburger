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

  // The end of a demo: every segment of the step bar flies off and lands as a
  // patty (the feedback one as the lettuce), then the bun drops on top.
  function serve(slide) { // the finished burger, no show
    clearTimeout(burgerTimer);
    var tower = slide.querySelector(".tower");
    if (!tower) return;
    tower.getAnimations({ subtree: true }).forEach(function (a) { a.cancel(); });
    slide.classList.remove("waiting");
    slide.classList.add("eaten");
    slide.querySelectorAll(".pips i").forEach(function (bit) { bit.style.visibility = ""; });
    var patties = tower.querySelectorAll(".patty").length;
    slide.querySelector(".said").textContent = patties + " steps, " + patties + " patties";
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
      bits.forEach(function (bit) { bit.style.visibility = "hidden"; });
      if (upright.matches) slide.scrollTo({ top: slide.scrollHeight, behavior: "smooth" }); // a phone: the burger is below
      layers.forEach(function (layer, i) {
        var end = to[i], wait = 260 + i * 105, bit = layer.getAttribute("data-bit");
        if (bit === null) { // the buns drop from above
          if (i) wait += 260;
          var drop = room.top - end.bottom - 20;
          layer.animate([
            { transform: "translateY(" + drop + "px)", easing: "cubic-bezier(.5,0,.9,.6)" },
            { transform: "none", offset: 0.62 },
            { transform: "scale(1.1,.72)", offset: 0.74 },
            { transform: "scale(.97,1.08)", offset: 0.87 },
            { transform: "none" }
          ], { duration: 620, delay: i ? wait : 0, fill: "backwards" });
          land = wait + 390;
          return;
        }
        var start = from[+bit];
        var x = start.left + start.width / 2 - end.left - end.width / 2;
        var y = start.top + start.height / 2 - end.top - end.height / 2;
        var thin = "scale(" + start.width / end.width + "," + start.height / end.height + ")";
        var arc = Math.min(0, y) * 0.45 - room.height * 0.05;
        layer.animate([
          { transform: "translate(" + x + "px," + y + "px) " + thin, easing: "cubic-bezier(.4,0,.8,.7)" },
          { transform: "translate(" + x * 0.45 + "px," + (y * 0.55 + arc * 0.5) + "px) rotate(" + (i % 2 ? 170 : -170) + "deg) scale(.8)", offset: 0.45, easing: "cubic-bezier(.3,.2,.7,1)" },
          { transform: "rotate(" + (i % 2 ? 360 : -360) + "deg)", offset: 0.78 },
          { transform: "rotate(" + (i % 2 ? 360 : -360) + "deg) scale(1.1,.7)", offset: 0.87 },
          { transform: "rotate(" + (i % 2 ? 360 : -360) + "deg)" }
        ], { duration: 760, delay: wait, fill: "backwards" });
        layer.lastElementChild.animate([{ opacity: 1 }, { opacity: 1, offset: 0.12 }, { opacity: 0, offset: 0.42 }, { opacity: 0 }],
          { duration: 760, delay: wait, fill: "backwards" });
      });
      tower.animate([ // the bun lands: the whole thing sags and sways, and holds
        { transform: "none" }, { transform: "scale(1.05,.9)", offset: 0.14 }, { transform: "scale(.98,1.03) rotate(2.4deg)", offset: 0.34 },
        { transform: "rotate(-1.8deg)", offset: 0.58 }, { transform: "rotate(.8deg)", offset: 0.8 }, { transform: "none" }
      ], { duration: 1100, delay: land });
      burgerTimer = setTimeout(function () {
        serve(slide);
      }, land + 1150);
    }, 1150); // the swipe is over and the capybara has stopped rocking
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
    if (target.closest("a, button, .gravy, .notes, input, textarea")) return;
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
