// jsdom lacks modal methods, initial focus and focus restoration.
const previousFocus = new WeakMap<HTMLDialogElement, HTMLElement>();
Object.defineProperties(HTMLDialogElement.prototype, {
  showModal: {
    value(this: HTMLDialogElement) {
      if (document.activeElement instanceof HTMLElement)
        previousFocus.set(this, document.activeElement);
      this.open = true;
      this.querySelector<HTMLElement>("[autofocus]")?.focus();
    },
  },
  close: {
    value(this: HTMLDialogElement) {
      if (!this.open) return;
      this.open = false;
      this.querySelector<HTMLElement>(":focus")?.blur();
      previousFocus.get(this)?.focus();
      queueMicrotask(() => this.dispatchEvent(new Event("close")));
    },
  },
});

export function escape() {
  for (const type of ["keydown", "keyup"]) {
    document.activeElement!.dispatchEvent(
      new KeyboardEvent(type, { key: "Escape", bubbles: true, cancelable: true }),
    );
  }
}
