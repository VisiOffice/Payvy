import type { DateInputProps } from '@astryxdesign/core/DateInput';
import { useState } from 'react';
import { useSession } from './session';

// Keep an explicit edit when the session refreshes across local midnight.
export function useCompanyDateInput() {
  const { today } = useSession().me;
  const [edited, setEdited] = useState<string>();
  return { today: today as NonNullable<DateInputProps['value']>, date: edited ?? today, setDate: setEdited };
}
