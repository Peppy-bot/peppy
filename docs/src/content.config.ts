import { defineCollection } from 'astro:content';
import { docsLoader, i18nLoader } from '@astrojs/starlight/loaders';
import { docsSchema, i18nSchema } from '@astrojs/starlight/schema';
import { z } from 'astro/zod';
import { releaseHtmlLoader } from './lib/releaseHtmlLoader.ts';

const docs = defineCollection({ loader: docsLoader(), schema: docsSchema() });

const i18n = defineCollection({
	loader: i18nLoader(),
	schema: i18nSchema({
		extend: z.object({
			'peppy.tryPlatform': z.string().optional(),
			'peppy.homeLabel': z.string().optional(),
			'peppy.switchToDark': z.string().optional(),
			'peppy.switchToLight': z.string().optional(),
			'peppy.languageLabel': z.string().optional(),
			'peppy.languageMenuLabel': z.string().optional(),
			'peppy.stackGraph.ariaLabel': z.string().optional(),
			'peppy.stackGraph.legendCommands': z.string().optional(),
			'peppy.stackGraph.legendReadiness': z.string().optional(),
			'peppy.stackGraph.legendEngineLinks': z.string().optional(),
			'peppy.stackGraph.caption': z.string().optional(),
			'peppy.stackGraph.pauseAnimation': z.string().optional(),
		}),
	}),
});

const releases = defineCollection({
	loader: releaseHtmlLoader(),
	schema: z.object({
		version: z.string(),
		date: z.date(),
		updated: z.date().optional(),
		description: z.string(),
	}),
});

export const collections = { docs, i18n, releases };
