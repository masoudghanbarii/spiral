import { z } from "zod";

// The data schemas (methodology §3.4): the single source of truth for the
// data-file shapes. Data-validation runs in scripts/validate.mjs.

export const crateSchema = z.object({
  name: z.string().min(1),
  purpose: z.string().min(10),
});

export const targetSchema = z.object({
  repo: z.string().regex(/^[\w.-]+\/[\w.-]+$/),
  default_branch: z.string().min(1),
  pipeline: z.string().min(1),
});

export const stageSchema = z.object({
  stage: z.string().regex(/^[a-z_]+$/),
  description: z.string().min(5),
});

export const crateListSchema = z.array(crateSchema);
export const targetListSchema = z.array(targetSchema);
export const stageListSchema = z.array(stageSchema);
