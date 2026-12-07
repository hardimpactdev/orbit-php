<?php

declare(strict_types=1);

use Illuminate\Database\Migrations\Migration;
use Illuminate\Support\Facades\DB;

return new class extends Migration
{
    public function up(): void
    {
        DB::statement(<<<'SQL'
            CREATE VIEW analytics_confirmed_caddy AS
            WITH evidence AS (
                SELECT o.id AS operation_id, o.target_id AS instance_id, route.value AS route_id, s.node_id
                FROM operations o
                JOIN operation_engine_steps s ON s.operation_id = o.id
                    AND s.action = 'config.apply' AND s.name = 'site-' || s.node_id || '-caddy' AND s.status = 'done'
                JOIN json_each(o.input, '$.tracking.publish') route
                WHERE o.kind = 'analytics.enable' AND o.target_type = 'instance' AND o.status = 'failed'
                    AND json_extract(o.state, '$.engine.owner') = 'rust'
                    AND EXISTS (
                        SELECT 1 FROM json_each(o.input, '$.analytics_publication.caddy') caddy
                        WHERE json_extract(caddy.value, '$.node_id') = s.node_id
                          AND json_type(caddy.value, '$.content') = 'text'
                    )
                UNION
                SELECT o.id, o.target_id, route.value, json_extract(caddy.value, '$.node_id')
                FROM operations o
                JOIN json_each(o.input, '$.tracking.publish') route
                JOIN json_each(o.input, '$.native_enable.retire.caddy') caddy
                WHERE o.kind = 'analytics.enable' AND o.target_type = 'instance' AND o.status = 'failed'
                    AND coalesce(json_extract(o.state, '$.engine.owner'), '') <> 'rust'
                    AND (o.failed_step LIKE 'Probe the tracking host%' OR o.failed_step LIKE 'Publish private DNS%')
                    AND json_type(caddy.value, '$.content') = 'text'
            )
            SELECT DISTINCT e.route_id, e.node_id
            FROM evidence e
            JOIN routes r ON r.id = e.route_id AND r.kind = 'analytics_tracking'
            JOIN route_analytics_trackings t ON t.route_id = r.id AND t.instance_id = e.instance_id
            JOIN operations o ON o.id = e.operation_id
            JOIN json_each(o.input, '$.tracking.snapshot') admitted ON json_extract(admitted.value, '$.id') = r.id
            WHERE r.domain = json_extract(admitted.value, '$.domain')
                AND r.node_id IS json_extract(admitted.value, '$.node_id')
                AND r.cluster_id IS json_extract(admitted.value, '$.cluster_id')
                AND r.publication = json_extract(admitted.value, '$.publication')
                AND r.transition_node_id IS json_extract(admitted.value, '$.transition_node_id')
                AND r.transition_cluster_id IS json_extract(admitted.value, '$.transition_cluster_id')
                AND NOT EXISTS (
                    SELECT 1 FROM operations d
                    WHERE d.kind = 'analytics.disable' AND d.target_type = 'instance' AND d.target_id = e.instance_id
                        AND d.id > e.operation_id
                        AND json_extract(d.state, '$.engine.publication_digests."' || e.node_id || '"."/etc/caddy/Caddyfile"') IS NOT NULL
                        AND EXISTS (
                            SELECT 1 FROM json_each(d.input, '$.tracking_snapshot') removed
                            WHERE json_extract(removed.value, '$.id') = e.route_id
                        )
                )
            SQL);
    }

    public function down(): void
    {
        DB::statement('DROP VIEW IF EXISTS analytics_confirmed_caddy');
    }
};
