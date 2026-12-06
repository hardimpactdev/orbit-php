create table nodes (id integer primary key, name text, user text, status text, cluster_id integer,
    tld text, wireguard_ip text, lan_ip text, wireguard_public_key text, instance_bridge text, platform text);
create table node_roles (id integer primary key, node_id integer, role text, status text,
    cluster_id integer, failed_step text, error_code text);
create table clusters (id integer primary key, state text, tld text);
create table routes (id integer primary key, kind text, domain text, node_id integer, cluster_id integer,
    status text, publication text, sites_published integer, replacement_step text, failed_step text,
    transition_node_id integer, transition_cluster_id integer, transition_dns_moved_at text,
    replaces_route_id integer, replaced_by_route_id integer);
create table route_targets (id integer, route_id integer, instance_id integer);
create table instances (id integer, node_id integer);
create table instance_removal_members (route_id integer, node_id integer, row_deleted_at text, abandoned_at text);
create table instance_transfers (source_route_id integer, destination_route_id integer, cutover_at text);
create table route_analytics_trackings (route_id integer, instance_id integer);
create table route_custom_proxies (route_id integer, node_id integer, upstream text, process_id integer);
create table node_access (consumer_node_id integer, serving_node_id integer);
create table processes (id integer, owner_id integer, owner_type text, runtime text, runtime_config text);
create table websocket_app_targets (id integer, route_id integer, websocket_app_id integer);
create table websocket_apps (id integer, key text, app_id text);
create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer);
create table operations (id integer, target_type text, target_id integer, kind text, status text, input text, state text);

insert into nodes (id,name,user,status,cluster_id,wireguard_ip,lan_ip,platform) values
    (2,'old-workload','orbit','active',null,'10.44.0.2',null,'linux'),
    (9,'new-workload','orbit','active',null,'10.44.0.9',null,'linux'),
    (10,'router','orbit','active',1,'10.44.0.10','192.0.2.10','linux'),
    (11,'ingress','orbit','active',1,'10.44.0.11','192.0.2.11','linux'),
    (12,'services','orbit','active',null,'10.44.0.12','192.0.2.12','linux');
insert into node_roles (id,node_id,role,status,cluster_id) values
    (1,2,'app-dev','active',null), (2,9,'app-dev','active',null),
    (3,10,'router','active',1), (4,11,'ingress','active',1),
    (5,12,'analytics','active',null), (6,12,'vpn','active',null);
insert into clusters values (1,'active','cluster.test');
insert into routes (id,kind,domain,node_id,cluster_id,status,publication,sites_published,replacement_step,transition_node_id) values
    (22,'analytics_tracking','stats.test',9,null,'activating','private',1,null,2),
    (23,'custom_proxy','service.example',null,1,'active','public',1,'public-activated',null);
insert into route_analytics_trackings values (22,7);
insert into route_custom_proxies (route_id,process_id) values (23,1);
insert into processes values (1,12,'App\Models\Node','docker','{"ports":["192.0.2.12:8080:80"]}');
