({snapshot, index, selector, text, clear, submit}) => {
  const key = Symbol.for("kumoba.browser.snapshot");
  if (snapshot) {
    const nodes = [];
    const elements = [];
    const compact = value => String(value ?? "").slice(0, 160).toWellFormed().replace(/\s+/g, " ").trim();
    const targets = 'a[href],button,input,textarea,select,summary,[contenteditable=true],[tabindex],[role="button"],[role="link"],[role="checkbox"],[role="textbox"],[role="menuitem"],[role="tab"]';
    let truncated = false;
    for (const el of document.querySelectorAll(targets)) {
      const {x,y,width,height} = el.getBoundingClientRect();
      if (!width || !height || !el.checkVisibility({opacityProperty:true,visibilityProperty:true})) continue;
      if (nodes.length === 150) { truncated = true; break; }
      elements.push({
        index: nodes.push(el), tag: el.localName, role: compact(el.getAttribute("role")),
        text: compact(el.innerText), label: compact(el.getAttribute("aria-label") || el.labels?.[0]?.innerText || el.placeholder || el.title),
        href: compact(el.href), value: el.type === "password" ? "" : compact(el.value),
        disabled: el.matches(":disabled,[aria-disabled=true]"), x,y,width,height
      });
    }
    document[key] = nodes;
    return {elements, truncated};
  }
  let el;
  try { el = selector ? document.querySelector(selector) : document[key]?.[index-1]; }
  catch { return {error:"Invalid CSS selector"}; }
  if (!el?.isConnected || el.ownerDocument !== document) return {error:"Element missing or stale. Refresh browser snapshot or check the selector"};
  if (el.matches(":disabled,[aria-disabled=true]")) return {error:"Element is disabled"};
  el.scrollIntoView({block:"nearest"});
  if (text === undefined) {
    el.click();
    return {ok:true};
  }
  if (el.readOnly || !(el.isContentEditable || el.matches('textarea,input:is([type=text],[type=password],[type=email],[type=url],[type=tel],[type=search],:not([type]))'))) return {error:"Expected an editable text field"};
  el.focus();
  if (document.activeElement !== el) return {error:"Cannot focus field"};
  const next = (clear ? "" : el.isContentEditable ? el.textContent : el.value) + text;
  if (el.isContentEditable) el.textContent = next;
  else {
    const proto = el.localName === "textarea" ? HTMLTextAreaElement : HTMLInputElement;
    Object.getOwnPropertyDescriptor(proto.prototype, "value").set.call(el,next);
  }
  el.dispatchEvent(new InputEvent("input",{bubbles:true,inputType:"insertText",data:text}));
  el.dispatchEvent(new Event("change",{bubbles:true}));
  if (submit) el.form?.requestSubmit();
  return {ok:true};
}
