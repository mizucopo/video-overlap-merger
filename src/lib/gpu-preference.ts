const key = "useGpu";

export async function bindGpuPreference(
  checkbox: Pick<HTMLInputElement, "checked" | "disabled" | "addEventListener">,
  note: Pick<HTMLElement, "textContent">,
  availability: Promise<boolean>,
  onSaveError: () => void,
): Promise<void> {
  checkbox.disabled = true;
  checkbox.checked = false;
  note.textContent = "GPU 支援を確認中…";
  try {
    if (!(await availability)) {
      note.textContent = "この環境では GPU 支援を利用できません。";
      return;
    }
  } catch {
    note.textContent = "GPU 支援を利用できるか確認できませんでした。";
    return;
  }

  note.textContent = "";
  checkbox.disabled = false;
  try {
    checkbox.checked = localStorage.getItem(key) !== "false";
  } catch {
    checkbox.checked = true;
  }
  checkbox.addEventListener("change", () => {
    try {
      localStorage.setItem(key, String(checkbox.checked));
    } catch {
      onSaveError();
    }
  });
}
