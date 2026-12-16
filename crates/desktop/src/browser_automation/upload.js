((args, resolve, fail) => {
  const input = resolve(args.ref);
  if (input.localName !== "input" || input.type !== "file") {
    fail("browser_unsupported", "browser_upload requires a file input.");
  }
  const transfer = new DataTransfer();
  for (const { name, type, dataBase64 } of args.files) {
    const binary = atob(dataBase64);
    const bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
    transfer.items.add(new File([bytes], name, { type }));
  }
  input.files = transfer.files;
  input.dispatchEvent(new Event("input", { bubbles: true }));
  input.dispatchEvent(new Event("change", { bubbles: true }));
  return {};
})
