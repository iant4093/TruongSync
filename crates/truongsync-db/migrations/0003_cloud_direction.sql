-- Migration 0003: Per-profile Cloud Sync direction ('two_way_additive' | 'push_only').
ALTER TABLE cloud_profiles ADD COLUMN direction TEXT NOT NULL DEFAULT 'two_way_additive';
