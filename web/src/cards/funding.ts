export type FundingMode = 'open' | 'per_bill';

export const cardFunding = {
  open: {
    name: 'Limit set at the bank',
    description: "Payvy doesn't change this card's limit.",
    title: (lastFour: string) => `Set ••${lastFour}'s limit at the bank`,
    confirm: 'Stop following bills',
    releaseNote: (vendor: string) =>
      `This card's limit is set at the bank, so releasing won't change what ${vendor} can charge.`,
  },
  per_bill: {
    name: 'Limit follows released bills',
    description: "The vendor can charge only what you've released.",
    title: (lastFour: string) => `Let ••${lastFour}'s limit follow released bills`,
    confirm: 'Change limit',
  },
};
