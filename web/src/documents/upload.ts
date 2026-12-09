// Which files the inbox takes, shared by every place a bill can be uploaded.
// Word and Excel files are converted to PDF by the server only when a
// converter is configured (`office_converter_available` on the start-up
// read and on `portal.whoami`/`portal.uploads`); the uploaders offer them
// only then. The server reads the type from the bytes either way.
export const ACCEPT_BASE =
  'application/pdf,image/png,image/jpeg,image/gif,image/webp,image/tiff';
const ACCEPT_OFFICE =
  ',.docx,.xlsx,application/vnd.openxmlformats-officedocument.wordprocessingml.document,application/vnd.openxmlformats-officedocument.spreadsheetml.sheet';
export function acceptFor(officeAvailable: boolean): string {
  return officeAvailable ? ACCEPT_BASE + ACCEPT_OFFICE : ACCEPT_BASE;
}
const MAX_BYTES = 25 * 1024 * 1024;
export function isOfficeFile(file: File): boolean {
  const type = file.type.toLowerCase();
  return (
    type === 'application/vnd.openxmlformats-officedocument.wordprocessingml.document' ||
    type === 'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet' ||
    /\.(docx|xlsx)$/i.test(file.name)
  );
}
function isInvoiceFile(file: File, officeAvailable: boolean): boolean {
  const type = file.type.toLowerCase();
  return (
    type === 'application/pdf' ||
    type.startsWith('image/') ||
    (officeAvailable && isOfficeFile(file)) ||
    /\.(pdf|png|jpe?g|gif|webp|tiff?)$/i.test(file.name) ||
    (officeAvailable && /\.(docx|xlsx)$/i.test(file.name))
  );
}
/** Files this page will take, and a sentence for each one it will not. */
export function chosen(list: File[], officeAvailable = false): { ok: File[]; problems: string[] } {
  const ok: File[] = [];
  const problems: string[] = [];
  for (const file of list) {
    if (file.size > MAX_BYTES) problems.push(`${file.name} is larger than 25 MB`);
    else if (!officeAvailable && isOfficeFile(file))
      problems.push(`${file.name} is a Word or Excel file, and this server can't convert them; send a PDF`);
    else if (!isInvoiceFile(file, officeAvailable))
      problems.push(
        officeAvailable
          ? `${file.name} isn't a PDF, a photo, a Word file or an Excel file`
          : `${file.name} isn't a PDF or a photo`,
      );
    else ok.push(file);
  }
  return { ok, problems };
}
export function base64(file: File): Promise<string> {
  return new Promise((resolve, reject) => {
    const r = new FileReader();
    r.onload = () => resolve(String(r.result).slice(String(r.result).indexOf(',') + 1));
    r.onerror = () => reject(r.error ?? new Error(`Couldn't read ${file.name}`));
    r.readAsDataURL(file);
  });
}
