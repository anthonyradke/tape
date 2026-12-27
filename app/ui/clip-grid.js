// A scrollable gallery with a full-size scrollbar. Keep the rows near the viewport mounted.
// The grid still chooses the column count, including in the narrower overlay.
"use strict";

class ClipGrid {
  constructor(viewport, card, onVisible) {
    this.viewport = viewport;
    this.card = card;
    this.onVisible = onVisible;
    this.items = [];
    this.rows = document.createElement("div");
    this.rows.className = "tile-rows";
    viewport.append(this.rows);
    viewport.addEventListener("scroll", () => this.draw(viewport.scrollTop), { passive: true });
    viewport.addEventListener("keydown", (e) => {
      if (e.altKey || e.metaKey || e.ctrlKey || e.shiftKey || e.defaultPrevented) return;
      const tile = e.target.closest(".tile");
      if (!tile || !this.stride) return;
      const at = this.first + Array.prototype.indexOf.call(this.rows.children, tile);
      const page = this.columns * Math.max(1, Math.floor(viewport.clientHeight / this.stride));
      const next = {
        ArrowLeft: at - 1, ArrowRight: at + 1,
        ArrowUp: at - this.columns, ArrowDown: at + this.columns,
        PageUp: at - page, PageDown: at + page,
        Home: 0, End: this.items.length - 1,
      }[e.key];
      if (next == null) return;
      e.preventDefault();
      this.focus(Math.max(0, Math.min(next, this.items.length - 1)));
    });
    new ResizeObserver(() => this.measure(viewport.scrollTop)).observe(viewport);
  }

  // The requested row may not exist in the DOM yet. Mount it before moving focus.
  focus(index) {
    if (!this.items[index] || !this.stride || !this.viewport.clientHeight) return;
    if (index < this.first || index >= this.end) {
      this.viewport.scrollTop = Math.floor(index / this.columns) * this.stride;
      this.draw(this.viewport.scrollTop);
    }
    const tile = this.rows.children[index - this.first];
    tile.focus({ preventScroll: true });
    tile.scrollIntoView({ block: "nearest", inline: "nearest" });
  }

  set(items, empty, reset) {
    const top = reset ? 0 : this.viewport.scrollTop;
    this.items = items;
    this.first = this.end = 0;
    if (!items.length) {
      this.rows.removeAttribute("style");
      this.rows.innerHTML = empty;
      this.stride = 0;
    } else if (this.stride && this.width === this.viewport.clientWidth) {
      // Searching or sorting doesn't change the tile size.
      this.draw(top);
      this.viewport.scrollTop = top;
    } else {
      this.rows.replaceChildren();
      this.measure(top);
    }
  }

  measure(top) {
    if (!this.items.length || !this.viewport.clientWidth) return;
    this.width = this.viewport.clientWidth;
    // All tiles have the same two lines below a 16:9 picture. Measure one at the actual
    // column width so changes in spacing, font metrics or window size don't add up over rows.
    this.rows.style.gridAutoRows = "";
    if (!this.rows.firstElementChild) {
      this.rows.innerHTML = this.card(this.items[0]);
      this.end = 1;
    }
    const style = getComputedStyle(this.rows);
    this.columns = style.gridTemplateColumns.split(" ").length;
    const height = Math.ceil(this.rows.firstElementChild.getBoundingClientRect().height);
    this.stride = height + parseFloat(style.rowGap);
    this.rows.style.gridAutoRows = `${height}px`;
    this.draw(top, true);
    this.viewport.scrollTop = top;
  }

  draw(top, resized = false) {
    if (!this.items.length || !this.stride || !this.viewport.clientHeight) return;
    const total = Math.ceil(this.items.length / this.columns);
    const count = Math.ceil(this.viewport.clientHeight / this.stride);
    const row = Math.min(Math.floor(Math.max(0, top) / this.stride), Math.max(0, total - count));
    const first = Math.max(0, row - 2) * this.columns;
    const end = Math.min(this.items.length, (row + count + 3) * this.columns);
    if (!resized && first === this.first && end === this.end) return;

    // Keep tiles in the intersection, including their loaded images and keyboard focus.
    const html = (a, b) => this.items.slice(a, b).map(this.card).join("");
    if (first >= this.end || end <= this.first) {
      this.rows.innerHTML = html(first, end);
    } else {
      for (let i = this.first; i < first; i++) this.rows.firstElementChild.remove();
      for (let i = this.end; i > end; i--) this.rows.lastElementChild.remove();
      if (first < this.first) this.rows.insertAdjacentHTML("afterbegin", html(first, this.first));
      if (end > this.end) this.rows.insertAdjacentHTML("beforeend", html(this.end, end));
    }
    this.first = first;
    this.end = end;
    this.rows.style.paddingTop = `${(first / this.columns) * this.stride}px`;
    this.rows.style.paddingBottom = `${(total - Math.ceil(end / this.columns)) * this.stride}px`;
    this.onVisible();
  }

  // Decode the visible part first, then the buffer on either side of it.
  nextMissing(unreadable) {
    const start = Math.max(this.first, Math.floor(this.viewport.scrollTop / this.stride) * this.columns);
    const missing = (i) => !this.items[i].thumb && !unreadable.has(this.items[i].key);
    for (let i = start; i < this.end; i++) if (missing(i)) return this.items[i];
    for (let i = Math.min(start, this.end) - 1; i >= this.first; i--) if (missing(i)) return this.items[i];
  }
}
