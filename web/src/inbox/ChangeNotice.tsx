import { CheckboxInput } from '@astryxdesign/core/CheckboxInput';

/**
 * "Email the vendor" when accepting a payee: on by default. Shown only when
 * someone would get the email (the vendor portal is on and the vendor has
 * portal contacts or a remittance address).
 */
export function ChangeNoticeCheckbox({
  to,
  value,
  onChange,
}: {
  to?: string[];
  value: boolean;
  onChange: (value: boolean) => void;
}) {
  if (!to?.length) return null;
  return (
    <CheckboxInput
      label="Email the vendor that its payment details changed"
      description={`Goes to ${to.join(', ')}. It has no link and no bank details, so the real vendor can call you if it didn't ask for this.`}
      value={value}
      onChange={onChange}
    />
  );
}
