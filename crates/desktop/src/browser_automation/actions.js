(async (command, args, resolve, fail, prepare = false, takeHover) => {
  const { ref, value } = args;

  // Bypass framework value trackers, as in Paseo's snapshot-engine fill script.
  function setValue(element, nextValue) {
    const view = element.ownerDocument.defaultView;
    const prototype = element.tagName === "INPUT" ? view.HTMLInputElement.prototype :
      element.tagName === "TEXTAREA" ? view.HTMLTextAreaElement.prototype : null;
    if (prototype) Object.getOwnPropertyDescriptor(prototype, "value").set.call(element, nextValue);
    else element.value = nextValue;
  }

  if (command === "fill" || command === "select") {
    const element = resolve(ref);
    element.scrollIntoView?.({ block: "center", inline: "center" });
    element.focus?.();
    if ("value" in element) {
      if (command === "fill") setValue(element, value);
      else element.value = value;
      element.dispatchEvent(new Event("input", { bubbles: true }));
      element.dispatchEvent(new Event("change", { bubbles: true }));
    } else if (command === "fill") {
      element.textContent = value;
      element.dispatchEvent(new InputEvent("input", { bubbles: true, inputType: "insertText", data: value }));
    } else {
      fail("browser_stale_ref", `Browser element reference ${ref} is stale. Take a new snapshot and try again.`);
    }
    return command === "select" ? { ref, value } : { ref };
  }

  const sleep = ms => new Promise(done => setTimeout(done, ms));
  function editable(element) {
    return element.isContentEditable || (!element.readOnly && !element.disabled &&
      (element.matches("textarea,select") || (element.matches("input") &&
        !["button","checkbox","color","file","hidden","image","radio","range","reset","submit"].includes(element.type))));
  }

  // Port of actionability.ts. Sample layout on timers even in background tabs.
  async function actionable(id, requiresEditable = false) {
    const deadline = performance.now() + 5000;
    while (performance.now() <= deadline) {
      const element = resolve(id);
      const rect = element.getBoundingClientRect();
      const style = getComputedStyle(element);
      if (!rect.width || !rect.height || style.visibility === "hidden" ||
          style.display === "none" || Number(style.opacity || "1") === 0 ||
          element.disabled || element.closest('[aria-disabled="true"],fieldset[disabled]') ||
          (requiresEditable && !editable(element))) {
        await sleep(25);
        continue;
      }
      element.scrollIntoView?.({ block: "center", inline: "center" });
      await sleep(16);
      const first = element.getBoundingClientRect();
      await sleep(16);
      if (resolve(id) !== element) continue;
      const second = element.getBoundingClientRect();
      if (["x", "y", "width", "height"].some(k => Math.abs(first[k] - second[k]) >= 0.25)) continue;
      const x = Math.max(0, Math.min(second.left + second.width / 2, window.innerWidth - 1));
      const y = Math.max(0, Math.min(second.top + second.height / 2, window.innerHeight - 1));
      const hit = document.elementFromPoint(x, y);
      if (hit && element.contains(hit)) return { element, hit, x, y };
      await sleep(25);
    }
    fail("browser_timeout", `Timed out waiting for browser element ${id} to become actionable.`);
  }

  function modifiers(keys) {
    return {
      ctrlKey: keys.includes("Control") || keys.includes("Ctrl"),
      altKey: keys.includes("Alt"), shiftKey: keys.includes("Shift"),
      metaKey: keys.includes("Meta") || keys.includes("Command"),
    };
  }
  const eventOptions = { bubbles: true, cancelable: true, composed: true, view: window };
  const button = args.button === "right" ? 2 : args.button === "middle" ? 1 : 0;
  const pressed = [1, 4, 2][button];
  function mouse(target, type, buttons = 0, detail = 0) {
    const pointer = type.startsWith("pointer");
    const EventClass = pointer && window.PointerEvent ? PointerEvent : MouseEvent;
    return (target.hit ?? target.element).dispatchEvent(new EventClass(type, {
      ...eventOptions, ...modifiers(args.modifiers ?? []),
      bubbles: !type.endsWith("enter"), clientX: target.x, clientY: target.y,
      pointerType: "mouse", pointerId: 1, isPrimary: true, button, buttons, detail,
    }));
  }
  function move(target, buttons = 0) {
    mouse(target, "pointermove", buttons);
    mouse(target, "mousemove", buttons);
  }
  function down(target, detail) {
    mouse(target, "pointerdown", pressed);
    if (mouse(target, "mousedown", pressed, detail)) target.element.focus?.({ preventScroll: true });
  }
  function up(target, detail) {
    mouse(target, "pointerup");
    mouse(target, "mouseup", 0, detail);
  }

  if (command === "drag") {
    const { sourceRef, targetRef } = args;
    const source = await actionable(sourceRef);
    const target = await actionable(targetRef);
    resolve(sourceRef);
    const result = { sourceRef, targetRef, sourceX: source.x, sourceY: source.y, targetX: target.x, targetY: target.y };
    if (prepare) return result;
    let dataTransfer;
    try { dataTransfer = new DataTransfer(); } catch { /* Unavailable in older WebKit. */ }
    function drag(at, type) {
      const options = { ...eventOptions, clientX: at.x, clientY: at.y, dataTransfer };
      let event;
      try { event = new DragEvent(type, options); }
      catch {
        event = new MouseEvent(type, options);
        Object.defineProperty(event, "dataTransfer", { value: dataTransfer });
      }
      (at.hit ?? at.element).dispatchEvent(event);
    }
    move(source);
    down(source, 1);
    move({ ...source, x: (source.x + target.x) / 2, y: (source.y + target.y) / 2 }, pressed);
    drag(source, "dragstart");
    move(target, pressed);
    drag(target, "dragenter");
    drag(target, "dragover");
    drag(target, "drop");
    drag(source, "dragend");
    up(target, 1);
    return result;
  }

  const target = ref ? await actionable(ref, command === "type") : null;
  const result = target ? { ref, x: target.x, y: target.y } : {};
  if (command === "hover" || command === "click") {
    if (prepare) return result;
    // A trusted move can win the race while the fallback awaits stable layout.
    if (takeHover && !takeHover()) return result;
    const path = [];
    for (let hit = target.hit; hit; hit = hit.parentElement) {
      path.push(hit);
    }
    mouse(target, "pointerover");
    mouse(target, "mouseover");
    for (const hit of path.reverse()) {
      mouse({ ...target, hit }, "pointerenter");
      mouse({ ...target, hit }, "mouseenter");
    }
    move(target);
    if (command === "click") {
      for (let count = 1; count <= (args.doubleClick ? 2 : 1); count++) {
        down(target, count);
        up(target, count);
        // A MouseEvent click invokes DOM activation with coordinates/modifiers.
        // Calling element.click() too would activate the control twice.
        mouse(target, button === 2 ? "contextmenu" : button === 1 ? "auxclick" : "click", 0, count);
      }
      if (args.doubleClick && button === 0) mouse(target, "dblclick", 0, 2);
    }
    return result;
  }

  if (command === "scroll") {
    const { deltaX, deltaY } = args;
    const x = target?.x ?? window.innerWidth / 2;
    const y = target?.y ?? window.innerHeight / 2;
    const element = target?.element ?? document.elementFromPoint(x, y) ?? document.scrollingElement;
    let scroller = element;
    while (scroller) {
      const style = getComputedStyle(scroller);
      if ((deltaY && /^(auto|scroll|overlay)$/.test(style.overflowY) && scroller.scrollHeight > scroller.clientHeight) ||
          (deltaX && /^(auto|scroll|overlay)$/.test(style.overflowX) && scroller.scrollWidth > scroller.clientWidth)) break;
      scroller = scroller.parentElement;
    }
    if ((element ?? window).dispatchEvent(new WheelEvent("wheel", { ...eventOptions, deltaX, deltaY, clientX: x, clientY: y }))) {
      (scroller ?? document.scrollingElement ?? window).scrollBy(deltaX, deltaY);
    }
    return { ...result, x, y, deltaX, deltaY };
  }

  const element = target?.element;
  element?.focus?.({ preventScroll: true });
  const active = element?.getRootNode()?.activeElement ?? document.activeElement ?? document.body;
  if (element && element.contains(active)) {
    if (element.setSelectionRange) {
      try { element.setSelectionRange(element.value.length, element.value.length); }
      catch { /* Some input types have no selection. */ }
    } else if (element.isContentEditable) {
      const selection = window.getSelection();
      selection.selectAllChildren(element);
      selection.collapseToEnd();
    }
  } else if (element && command === "type") {
    fail("browser_timeout", `Browser element ${ref} did not accept focus for typing. Click it first and try again.`);
  }

  if (prepare) return command === "keypress" ? { ...result, key: args.key } : result;

  function edit(text, action = "insertText") {
    if (!editable(active) || active.matches("select")) return;
    if (document.execCommand?.(action, false, text)) return;
    const inputType = action === "delete" ? "deleteContentBackward" :
      action === "forwardDelete" ? "deleteContentForward" : "insertText";
    if ("value" in active) {
      const previous = active.value;
      let start = active.selectionStart ?? previous.length;
      let end = active.selectionEnd ?? start;
      if (start === end && action === "delete") start = Math.max(0, start - 1);
      if (start === end && action === "forwardDelete") end++;
      setValue(active, previous.slice(0, start) + text + previous.slice(end));
      try { active.setSelectionRange(start + text.length, start + text.length); } catch {}
    } else {
      const selection = window.getSelection();
      if (!selection.rangeCount || !active.contains(selection.anchorNode)) return;
      if (selection.isCollapsed && action !== "insertText") {
        selection.modify("extend", action === "delete" ? "backward" : "forward", "character");
      }
      const range = selection.getRangeAt(0);
      range.deleteContents();
      if (text) {
        const node = document.createTextNode(text);
        range.insertNode(node);
        selection.collapse(node, text.length);
      }
    }
    active.dispatchEvent(new InputEvent("input", { bubbles: true, inputType, data: text || null }));
  }
  if (command === "type") {
    edit(args.text);
    return result;
  }

  function implicitSubmit(form) {
    // form.elements omits image buttons. Search the whole tree for external submitters too.
    const buttons = form.getRootNode().querySelectorAll(
      "button:not([type]),button[type=submit],input[type=submit],input[type=image]"
    );
    const submitter = Array.from(buttons).find(el => el.form === form);
    if (submitter) {
      if (!submitter.matches(":disabled")) submitter.click();
      return;
    }
    const fields = Array.from(form.elements).filter(el => el.matches("input") &&
      ["text", "search", "tel", "url", "email", "password", "date", "month", "week",
        "time", "datetime-local", "number"].includes(el.type));
    if (fields.length === 1) form.requestSubmit();
  }

  const parts = args.key.split("+");
  const rawKey = parts.pop() || "+";
  const flags = modifiers(parts);
  const key = rawKey === "Space" ? " " : flags.shiftKey && [...rawKey].length === 1 ? rawKey.toUpperCase() : rawKey;
  const code = /^[a-z]$/i.test(key) ? "Key" + key.toUpperCase() :
    /^[0-9]$/.test(key) ? "Digit" + key : key === " " ? "Space" : key;
  const send = type => active.dispatchEvent(new KeyboardEvent(type, { ...eventOptions, ...flags, key, code }));
  let activateSpace = false;
  if (send("keydown") && send("keypress")) {
    if (flags.ctrlKey || flags.metaKey) {
      if (key.toLowerCase() === "a") {
        if (active.select) active.select();
        else document.execCommand?.("selectAll");
      }
    } else if (key === "Tab") {
      const candidates = Array.from(document.querySelectorAll("a[href],button,input,select,textarea,[tabindex],[contenteditable]"))
        .filter(el => el.tabIndex >= 0 && !el.matches(":disabled") && el.getClientRects().length && getComputedStyle(el).visibility !== "hidden");
      const index = candidates.indexOf(active);
      const next = flags.shiftKey ? (index <= 0 ? candidates.length - 1 : index - 1) : (index + 1) % candidates.length;
      candidates[next]?.focus();
    } else if (key === "Enter") {
      if (active.matches("button,a[href],input[type=button],input[type=submit]")) active.click();
      else if (active.matches("textarea") || active.isContentEditable) edit("\n");
      else if (active.form) implicitSubmit(active.form);
    } else if (key === " " && active.matches(
      "button,input[type=button],input[type=submit],input[type=reset],input[type=image],input[type=checkbox],input[type=radio],summary,[role=button]"
    )) {
      activateSpace = true;
    } else if (key === "Backspace" || key === "Delete") {
      edit("", key === "Backspace" ? "delete" : "forwardDelete");
    } else if ([...key].length === 1 && !flags.altKey) {
      edit(key);
    }
  }
  if (send("keyup") && activateSpace) active.click();
  return { ...result, key: args.key };
})
