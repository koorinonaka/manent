// Manent LP. The inline script in <head> has already decided the language (html[lang]).
// The page is two trees, one per language (.t[lang]); CSS shows one of them.
(function () {
  'use strict';
  var root = document.documentElement;
  var tree = function (l) { return document.querySelector('.t[lang="' + l + '"]'); };

  // ---------- Japanese line breaks where word-break: auto-phrase is missing (Safari, Firefox) ----------
  // Without it a line may break inside a word (写 / ります). Allow breaks only before a segment that starts
  // with a non-hiragana word, so particles and endings stay with the word before them; keep-all does the rest.
  var noPhrase = !(window.CSS && CSS.supports('word-break', 'auto-phrase'));
  if (noPhrase && window.Intl && Intl.Segmenter) {
    var seg = new Intl.Segmenter('ja', { granularity: 'word' });
    tree('ja').querySelectorAll('p, h1, h2, dt, dd').forEach(function (el) {
      var walk = document.createTreeWalker(el, NodeFilter.SHOW_TEXT), nodes = [];
      while (walk.nextNode()) if (/[぀-ヿ一-鿿]/.test(walk.currentNode.data)) nodes.push(walk.currentNode);
      nodes.forEach(function (n) {
        var frag = document.createDocumentFragment(), buf = '';
        Array.from(seg.segment(n.data)).forEach(function (s) {
          if (buf && s.isWordLike && /^[^぀-ゟー]/.test(s.segment) && !/[「（(\s]$/.test(buf)) {
            frag.append(buf, document.createElement('wbr'));
            buf = '';
          }
          buf += s.segment;
        });
        frag.append(buf);
        n.replaceWith(frag);
      });
      el.style.wordBreak = 'keep-all';
      el.style.overflowWrap = 'anywhere';
    });
  }

  // ---------- Language ----------
  function setLang(l) {
    var t = tree(l);
    root.lang = l;
    document.title = t.getAttribute('data-title');
    document.querySelector('meta[name="description"]').content = t.getAttribute('data-desc');
  }
  if (root.lang === 'en') setLang('en');
  document.querySelectorAll('button[data-lang]').forEach(function (b) {
    b.addEventListener('click', function () {
      var l = b.getAttribute('data-lang');
      setLang(l);
      try { localStorage.setItem('manent-lp-lang', l); } catch (e) {}
      tree(l).querySelector('button[data-lang]').focus();
    });
  });

  // ---------- The showreel shrinks into the pin's place over the first 60% of a screen, then stays there like every pin ----------
  if (!matchMedia('(prefers-reduced-motion: reduce)').matches) {
    var pins = document.querySelectorAll('.p0');
    var shrink = function () {
      var k = Math.min(1, Math.max(0, scrollY / (innerHeight * 0.6)));
      k = k * k * (3 - 2 * k);
      pins.forEach(function (p) { p.style.setProperty('--k', k); p.classList.toggle('on', k > 0.75); });
    };
    addEventListener('scroll', shrink, { passive: true });
    addEventListener('resize', shrink);
    shrink();
  }

  // ---------- At the top of the page, and while iOS pulls it further down (scrollY below 0) ----------
  var edge = function () {
    document.body.classList.toggle('pull', scrollY < 0);
    var m = tree(root.lang === 'en' ? 'en' : 'ja').querySelector('main').getBoundingClientRect();
    document.body.classList.toggle('sea', m.top >= innerHeight || m.bottom <= innerHeight);
  };
  addEventListener('scroll', edge, { passive: true });
  edge();

  // ---------- The showreel's own buttons: the browser's controls cover the picture on a phone ----------
  document.querySelectorAll('.vb').forEach(function (g) {
    var v = g.parentNode.querySelector('video'), play = g.children[0], sound = g.children[1];
    var show = function (b, on) { b.classList.toggle('is-on', on); b.setAttribute('aria-label', b.getAttribute(on ? 'data-on' : 'data-off')); };
    var sync = function () { show(play, !v.paused); show(sound, !v.muted); };
    play.addEventListener('click', function () { if (v.paused) { var p = v.play(); if (p) p.catch(function () {}); } else v.pause(); });
    sound.addEventListener('click', function () { v.muted = !v.muted; });
    ['play', 'pause', 'volumechange'].forEach(function (e) { v.addEventListener(e, sync); });
    g.hidden = false;
    sync();
  });

  // ---------- Videos play while their section is on screen, in the shown language only; a video the reader paused stays paused ----------
  // The section is watched, not the video: a video in a position:fixed layer always counts as on screen.
  if (window.IntersectionObserver && !matchMedia('(prefers-reduced-motion: reduce)').matches) {
    document.querySelectorAll('video').forEach(function (v) {
      var wanted = true, seen = false;
      new IntersectionObserver(function (es) {
        var now = es[es.length - 1].isIntersecting;
        if (now && wanted) { var p = v.play(); if (p) p.catch(function () {}); }
        if (!now && seen) { wanted = !v.paused; v.pause(); }
        seen = now;
      }).observe(v.closest('section, header'));
    });
  }

  // The closing screen is a fixed layer that its section uncovers, so focus alone does not scroll to it.
  document.querySelectorAll('.end').forEach(function (e) {
    e.addEventListener('focusin', function (ev) {
      if (ev.target.matches(':focus-visible')) e.scrollIntoView({ block: 'end' });
    });
  });

  // ---------- Download: the latest Manent-Setup-*.exe; on any failure the links stay on releases/latest ----------
  if (window.fetch) {
    fetch('https://api.github.com/repos/koorinonaka/manent/releases/latest', { headers: { Accept: 'application/vnd.github+json' } })
      .then(function (r) { return r.ok ? r.json() : null; })
      .then(function (rel) {
        if (!rel || !rel.tag_name || !rel.assets) return;
        var find = function (re) { return rel.assets.filter(function (a) { return re.test(a.name) && a.browser_download_url; })[0]; };
        var exe = find(/^Manent-Setup-.*\.exe$/), zip = find(/-portable\.zip$/);
        if (!exe) return;
        document.querySelectorAll('a[data-dl]').forEach(function (a) { a.href = exe.browser_download_url; });
        if (zip) document.querySelectorAll('a[data-dl-zip]').forEach(function (a) { a.href = zip.browser_download_url; });
      })
      .catch(function () {});
  }
})();
