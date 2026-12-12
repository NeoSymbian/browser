// SPDX-License-Identifier: Apache-2.0
// NEOWEBE's reading view (browser WB10k): Options › Reading view runs this in the shown page. The first run finds the
// article and shows it alone, restyled for the phone; every later run toggles back and forth. The page is changed in
// place (no reload, no resize): its body is set aside and a new one holds a cleaned copy of the article; its style
// sheets are switched off with media="not all". Our own heuristic: the element whose paragraphs hold the most text
// that isn't links wins. No \p{} classes: this SpiderMonkey has no ICU.
(() => {
  if (window.__neoreader) return window.__neoreader.toggle();

  // what never belongs in the reading view
  const DROP = 'script,style,noscript,iframe,frame,object,embed,form,button,input,select,textarea,nav,aside,footer,' +
    'svg,canvas,dialog,[role=navigation],[role=complementary],[role=banner],[role=contentinfo],[aria-hidden=true],' +
    '[hidden],.mw-editsection,.navbox,.reflist .mw-cite-backlink';
  const BLOCKS = 'p,pre,blockquote,li,td,dd';
  // list items and cells count for less than paragraphs: a page's longest list is mostly links or references
  const WEIGHT = { P: 1, PRE: 1, BLOCKQUOTE: 1 };

  const textOf = el => (el.textContent || '').replace(/\s+/g, ' ').trim();
  const linkText = el => {
    let n = 0;
    for (const a of el.querySelectorAll('a')) n += textOf(a).length;
    return n;
  };

  // the paragraph text in `el` that isn't links
  function prose(el) {
    let n = 0;
    for (const p of el.querySelectorAll('p,pre,blockquote')) {
      const len = textOf(p).length;
      if (len >= 40) n += len - linkText(p);
    }
    return n;
  }

  // score the parents of the text blocks: a block's own text, less its links, to its parent, half to the grandparent
  function best() {
    const scores = new Map();
    const add = (el, v) => {
      if (el && el !== document.documentElement) scores.set(el, (scores.get(el) || 0) + v);
    };
    for (const b of document.body.querySelectorAll(BLOCKS)) {
      const len = textOf(b).length;
      if (len < 40) continue;
      const v = (Math.max(0, len - linkText(b)) + (textOf(b).split(',').length - 1) * 10) * (WEIGHT[b.tagName] || 0.25);
      add(b.parentElement, v);
      add(b.parentElement && b.parentElement.parentElement, v / 2);
    }
    let top = null, topScore = 0;
    for (const [el, v] of scores) {
      if (v > topScore) {
        top = el;
        topScore = v;
      }
    }
    if (topScore < 300) return document.body;
    // an article split in sections (Wikipedia's mobile pages) has them in an ancestor: take the highest one that
    // holds half as much paragraph text again
    for (let a = top.parentElement; a && a !== document.body; a = a.parentElement)
      if (prose(a) >= prose(top) * 1.5) top = a;
    return top;
  }

  // a copy of `el` without scripts, chrome, link lists, empty blocks or attributes besides the ones we read
  function cleaned(el) {
    const copy = el.cloneNode(true);
    lazyImages(copy);
    for (const d of copy.querySelectorAll(DROP)) d.remove();
    for (const list of copy.querySelectorAll('ul,ol,table,div,section')) {
      const len = textOf(list).length;
      if (len > 0 && len < 1500 && linkText(list) / len > 0.6) list.remove();
    }
    const KEEP = { href: 1, src: 1, alt: 1, colspan: 1, rowspan: 1 };
    for (const n of [copy, ...copy.querySelectorAll('*')]) {
      for (const a of Array.from(n.attributes)) if (!KEEP[a.name]) n.removeAttribute(a.name);
      if (n.tagName === 'IMG') {
        if (!n.getAttribute('src')) n.remove();
      } else if (!n.children.length && !textOf(n) && !/^(BR|HR|TD|TH)$/.test(n.tagName)) {
        n.remove();
      }
    }
    return copy;
  }

  // lazy-loaded images keep their real address in data-src: into src, before the attributes go
  function lazyImages(el) {
    for (const img of el.querySelectorAll('img')) {
      const real = img.getAttribute('data-src') || img.getAttribute('data-original');
      if (real && !img.getAttribute('src')) img.setAttribute('src', real);
    }
  }

  const CSS = 'html{background:#fbf9f4!important}' +
    'body{max-width:38em;margin:0 auto!important;padding:20px 18px 64px!important;background:#fbf9f4!important;' +
    'color:#202122!important;font:18px/1.6 Georgia,"DejaVu Serif",serif!important;overflow-wrap:break-word}' +
    'body *{max-width:100%;float:none!important;position:static!important}' +
    'h1{font-size:1.6em;line-height:1.25;margin:.2em 0 .1em}h2{font-size:1.3em}h3{font-size:1.1em}' +
    'img,video{height:auto;display:block;margin:.8em auto}a{color:#3366cc}' +
    'pre,code{font-family:"DejaVu Sans Mono",monospace;font-size:.85em}pre{white-space:pre-wrap;background:#f0ede6;padding:.6em}' +
    'blockquote{margin:1em 0;padding-left:1em;border-left:3px solid #c8ccd1;color:#54595d}' +
    'table{display:block;overflow-x:auto;border-collapse:collapse}td,th{border:1px solid #d6d2c8;padding:.3em}' +
    '.__neoreader-site{font:14px sans-serif;color:#72777d;margin-bottom:.4em}';

  const R = {
    on: false,
    page: null, // the page's own body, set aside
    reader: null,
    sheets: [], // [element, its media attribute or null]
    added: [], // our <style> and, when the page had none, a viewport <meta>
    scroll: 0,
    build() {
      const src = best();
      const body = document.createElement('body');
      const site = document.createElement('div');
      site.className = '__neoreader-site';
      site.textContent = location.hostname;
      body.appendChild(site);
      const article = cleaned(src);
      // the title, unless the article starts with it
      const h1 = article.querySelector('h1') || document.querySelector('h1');
      const title = textOf(h1 || { textContent: document.title });
      if (title && !article.querySelector('h1')) {
        const t = document.createElement('h1');
        t.textContent = title;
        body.appendChild(t);
      }
      while (article.firstChild) body.appendChild(article.firstChild);
      return body;
    },
    toggle() {
      const html = document.documentElement;
      if (!this.on) {
        if (!document.body) return false;
        this.scroll = window.scrollY;
        this.page = document.body;
        if (!this.reader) this.reader = this.build();
        this.sheets = Array.from(document.querySelectorAll('link[rel~=stylesheet],head style'))
          .map(s => [s, s.getAttribute('media')]);
        // both ways: a sheet that hasn't loaded yet has no .sheet
        for (const [s] of this.sheets) {
          s.setAttribute('media', 'not all');
          if (s.sheet) s.sheet.disabled = true;
        }
        const css = document.createElement('style');
        css.textContent = CSS;
        this.added = [css];
        if (!document.querySelector('meta[name=viewport]')) {
          const m = document.createElement('meta');
          m.name = 'viewport';
          m.content = 'width=device-width, initial-scale=1';
          this.added.push(m);
        }
        const head = document.head || html;
        for (const a of this.added) head.appendChild(a);
        html.replaceChild(this.reader, this.page);
        window.scrollTo(0, 0);
        this.on = true;
      } else {
        html.replaceChild(this.page, this.reader);
        for (const [s, m] of this.sheets) {
          if (m === null) s.removeAttribute('media');
          else s.setAttribute('media', m);
          if (s.sheet) s.sheet.disabled = false;
        }
        for (const a of this.added) a.remove();
        window.scrollTo(0, this.scroll);
        this.on = false;
      }
      return this.on;
    },
  };
  window.__neoreader = R;
  return R.toggle();
})();
