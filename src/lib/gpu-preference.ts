const key = "useGpu";

export function bindGpuPreference(
  checkbox: Pick<HTMLInputElement, "checked" | "addEventListener">,
  onSaveError: () => void,
): void {
  try {
    checkbox.checked = localStorage.getItem(key) === "true";
  } catch {
    checkbox.checked = false;
  }
  checkbox.addEventListener("change", () => {
    try {
      localStorage.setItem(key, String(checkbox.checked));
    } catch {
      onSaveError();
    }
  });
}
