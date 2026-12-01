import { z } from 'zod';
import { startAttemptIdSchema } from './start-attempt.js';
import { streamStateSchema } from './types.js';

export const stopSettlementParamsSchema = z.object({ attempt_id: startAttemptIdSchema });
export type StopSettlementParams = z.infer<typeof stopSettlementParamsSchema>;

export const stopSettlementOutcomeSchema = z.enum([
	'held',
	'retiring',
	'released',
	'quarantined',
	'unknown',
]);
export type StopSettlementOutcome = z.infer<typeof stopSettlementOutcomeSchema>;

export const stopSettlementResultSchema = stopSettlementParamsSchema.extend({
	outcome: stopSettlementOutcomeSchema,
	state: streamStateSchema,
	held: z.boolean(),
});
export type StopSettlementResult = z.infer<typeof stopSettlementResultSchema>;
