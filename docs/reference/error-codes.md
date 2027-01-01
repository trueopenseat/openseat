# Error codes

This page is generated from `ErrorCode::ALL` in `crates/openseat-types/src/error.rs` by the test `the_error_codes_page_is_current` in `crates/openseat-types/tests/reference.rs`. Do not edit it. To refresh it, run `OPENSEAT_UPDATE_DOCS=1 cargo test -p openseat-types --test reference` and commit the file.

Each code has an entry in [Troubleshooting](../troubleshooting.md) that says what it means and what to do. The fault says who has to act.

## auth

| Code | HTTP | Fault |
| --- | --- | --- |
| [`auth.invalid_credentials`](../troubleshooting.md#authinvalid_credentials) | 401 | caller |
| [`auth.token_expired`](../troubleshooting.md#authtoken_expired) | 401 | caller |
| [`auth.throttled`](../troubleshooting.md#auththrottled) | 429 | caller |
| [`auth.busy`](../troubleshooting.md#authbusy) | 503 | caller |
| [`auth.password_change_required`](../troubleshooting.md#authpassword_change_required) | 403 | caller |
| [`auth.forbidden`](../troubleshooting.md#authforbidden) | 403 | caller |
| [`auth.origin_refused`](../troubleshooting.md#authorigin_refused) | 403 | caller |
| [`auth.review_required`](../troubleshooting.md#authreview_required) | 403 | caller |
| [`auth.fresh_signin_required`](../troubleshooting.md#authfresh_signin_required) | 403 | caller |
| [`auth.no_account`](../troubleshooting.md#authno_account) | 403 | caller |
| [`auth.username_taken`](../troubleshooting.md#authusername_taken) | 403 | caller |
| [`auth.account_disabled`](../troubleshooting.md#authaccount_disabled) | 403 | caller |
| [`auth.provider_unavailable`](../troubleshooting.md#authprovider_unavailable) | 503 | operator |
| [`auth.provider_misconfigured`](../troubleshooting.md#authprovider_misconfigured) | 503 | operator |
| [`auth.provider_error`](../troubleshooting.md#authprovider_error) | 400 | caller |
| [`auth.recent_signin_required`](../troubleshooting.md#authrecent_signin_required) | 403 | caller |
| [`auth.account_mismatch`](../troubleshooting.md#authaccount_mismatch) | 403 | operator |

## access

| Code | HTTP | Fault |
| --- | --- | --- |
| [`access.unchecked`](../troubleshooting.md#accessunchecked) | 500 | hub |

## review

| Code | HTTP | Fault |
| --- | --- | --- |
| [`review.expired`](../troubleshooting.md#reviewexpired) | 410 | caller |
| [`review.used`](../troubleshooting.md#reviewused) | 409 | caller |
| [`review.object_changed`](../troubleshooting.md#reviewobject_changed) | 409 | caller |
| [`review.too_many`](../troubleshooting.md#reviewtoo_many) | 429 | caller |

## request

| Code | HTTP | Fault |
| --- | --- | --- |
| [`request.invalid`](../troubleshooting.md#requestinvalid) | 400 | caller |
| [`request.not_found`](../troubleshooting.md#requestnot_found) | 404 | caller |
| [`request.too_large`](../troubleshooting.md#requesttoo_large) | 413 | caller |
| [`request.rate_limited`](../troubleshooting.md#requestrate_limited) | 429 | caller |
| [`request.timeout`](../troubleshooting.md#requesttimeout) | 408 | caller |
| [`request.not_built`](../troubleshooting.md#requestnot_built) | 501 | hub |

## settings

| Code | HTTP | Fault |
| --- | --- | --- |
| [`settings.invalid`](../troubleshooting.md#settingsinvalid) | 400 | caller |
| [`settings.reserved_name`](../troubleshooting.md#settingsreserved_name) | 400 | caller |
| [`settings.new_spec_not_ready`](../troubleshooting.md#settingsnew_spec_not_ready) | none | bundle |

## role

| Code | HTTP | Fault |
| --- | --- | --- |
| [`role.not_found`](../troubleshooting.md#rolenot_found) | 400 | caller |
| [`role.locked`](../troubleshooting.md#rolelocked) | 409 | caller |
| [`role.seeded`](../troubleshooting.md#roleseeded) | 409 | caller |
| [`role.in_use`](../troubleshooting.md#rolein_use) | 409 | caller |
| [`role.too_many`](../troubleshooting.md#roletoo_many) | 409 | caller |
| [`role.cluster_mixed`](../troubleshooting.md#rolecluster_mixed) | 409 | operator |
| [`role.invalid`](../troubleshooting.md#roleinvalid) | 400 | caller |
| [`role.permission_unknown`](../troubleshooting.md#rolepermission_unknown) | 400 | caller |
| [`role.permission_reserved`](../troubleshooting.md#rolepermission_reserved) | 400 | caller |
| [`role.reach_too_narrow`](../troubleshooting.md#rolereach_too_narrow) | 400 | caller |
| [`role.not_held`](../troubleshooting.md#rolenot_held) | 403 | caller |
| [`role.target_exceeds`](../troubleshooting.md#roletarget_exceeds) | 403 | caller |

## galaxy

| Code | HTTP | Fault |
| --- | --- | --- |
| [`galaxy.not_found`](../troubleshooting.md#galaxynot_found) | 404 | caller |
| [`galaxy.space_not_in`](../troubleshooting.md#galaxyspace_not_in) | 404 | caller |
| [`galaxy.not_empty`](../troubleshooting.md#galaxynot_empty) | 409 | caller |
| [`galaxy.last_owner`](../troubleshooting.md#galaxylast_owner) | 409 | caller |
| [`galaxy.cluster_mixed`](../troubleshooting.md#galaxycluster_mixed) | 409 | operator |
| [`galaxy.owner_attachment`](../troubleshooting.md#galaxyowner_attachment) | 409 | caller |
| [`galaxy.at_limit`](../troubleshooting.md#galaxyat_limit) | 409 | caller |
| [`galaxy.turned_off`](../troubleshooting.md#galaxyturned_off) | 403 | operator |

## volume

| Code | HTTP | Fault |
| --- | --- | --- |
| [`volume.not_found`](../troubleshooting.md#volumenot_found) | 404 | caller |
| [`volume.in_use`](../troubleshooting.md#volumein_use) | 409 | caller |
| [`volume.backend_mismatch`](../troubleshooting.md#volumebackend_mismatch) | 409 | caller |
| [`volume.writer_taken`](../troubleshooting.md#volumewriter_taken) | 409 | caller |
| [`volume.no_room`](../troubleshooting.md#volumeno_room) | 409 | operator |
| [`volume.unsupported`](../troubleshooting.md#volumeunsupported) | 409 | operator |
| [`volume.quota_unavailable`](../troubleshooting.md#volumequota_unavailable) | 409 | operator |
| [`volume.over_quota`](../troubleshooting.md#volumeover_quota) | 409 | caller |
| [`volume.path_invalid`](../troubleshooting.md#volumepath_invalid) | 400 | caller |
| [`volume.too_many`](../troubleshooting.md#volumetoo_many) | 400 | caller |

## offer

| Code | HTTP | Fault |
| --- | --- | --- |
| [`offer.not_found`](../troubleshooting.md#offernot_found) | 404 | caller |
| [`offer.expired`](../troubleshooting.md#offerexpired) | 409 | caller |

## token

| Code | HTTP | Fault |
| --- | --- | --- |
| [`token.scope_invalid`](../troubleshooting.md#tokenscope_invalid) | 400 | caller |
| [`token.scope_too_many`](../troubleshooting.md#tokenscope_too_many) | 400 | caller |
| [`token.scope_not_held`](../troubleshooting.md#tokenscope_not_held) | 403 | caller |

## conflict

| Code | HTTP | Fault |
| --- | --- | --- |
| [`conflict.revision`](../troubleshooting.md#conflictrevision) | 409 | caller |
| [`conflict.name_taken`](../troubleshooting.md#conflictname_taken) | 409 | caller |
| [`conflict.address_taken`](../troubleshooting.md#conflictaddress_taken) | 409 | caller |
| [`conflict.address_limit`](../troubleshooting.md#conflictaddress_limit) | 409 | caller |

## user

| Code | HTTP | Fault |
| --- | --- | --- |
| [`user.self_lockout`](../troubleshooting.md#userself_lockout) | 409 | caller |

## deploy

| Code | HTTP | Fault |
| --- | --- | --- |
| [`deploy.in_progress`](../troubleshooting.md#deployin_progress) | 409 | caller |
| [`deploy.type_mismatch`](../troubleshooting.md#deploytype_mismatch) | 409 | caller |
| [`deploy.bundle_rejected`](../troubleshooting.md#deploybundle_rejected) | 400 | bundle |
| [`deploy.interrupted`](../troubleshooting.md#deployinterrupted) | none | hub |
| [`deploy.cancelled`](../troubleshooting.md#deploycancelled) | none | caller |
| [`deploy.migration_failed`](../troubleshooting.md#deploymigration_failed) | 409 | bundle |
| [`deploy.migration_timeout`](../troubleshooting.md#deploymigration_timeout) | none | bundle |
| [`deploy.unchecked_replace`](../troubleshooting.md#deployunchecked_replace) | none | hub |

## plan

| Code | HTTP | Fault |
| --- | --- | --- |
| [`plan.unknown_type`](../troubleshooting.md#planunknown_type) | none | bundle |
| [`plan.invalid_project_file`](../troubleshooting.md#planinvalid_project_file) | none | bundle |
| [`plan.lockfile_missing`](../troubleshooting.md#planlockfile_missing) | none | bundle |
| [`plan.missing_package`](../troubleshooting.md#planmissing_package) | none | bundle |
| [`plan.limit_exceeded`](../troubleshooting.md#planlimit_exceeded) | none | operator |
| [`plan.script_limit`](../troubleshooting.md#planscript_limit) | none | hub |
| [`plan.script_error`](../troubleshooting.md#planscript_error) | none | hub |
| [`plan.tool_unavailable`](../troubleshooting.md#plantool_unavailable) | none | operator |
| [`plan.mode_unsupported`](../troubleshooting.md#planmode_unsupported) | none | operator |
| [`plan.cluster_mixed`](../troubleshooting.md#plancluster_mixed) | 409 | operator |

## binary

| Code | HTTP | Fault |
| --- | --- | --- |
| [`binary.not_allowed`](../troubleshooting.md#binarynot_allowed) | 403 | caller |
| [`binary.too_large`](../troubleshooting.md#binarytoo_large) | none | bundle |
| [`binary.not_elf`](../troubleshooting.md#binarynot_elf) | none | bundle |
| [`binary.wrong_architecture`](../troubleshooting.md#binarywrong_architecture) | none | bundle |
| [`binary.libc_unsupported`](../troubleshooting.md#binarylibc_unsupported) | none | bundle |
| [`binary.glibc_too_new`](../troubleshooting.md#binaryglibc_too_new) | none | bundle |
| [`binary.library_missing`](../troubleshooting.md#binarylibrary_missing) | none | bundle |

## restore

| Code | HTTP | Fault |
| --- | --- | --- |
| [`restore.package_build_failed`](../troubleshooting.md#restorepackage_build_failed) | none | bundle |
| [`restore.unsupported_source`](../troubleshooting.md#restoreunsupported_source) | none | bundle |
| [`restore.lockfile_outdated`](../troubleshooting.md#restorelockfile_outdated) | none | bundle |
| [`restore.lockfile_version`](../troubleshooting.md#restorelockfile_version) | none | bundle |
| [`restore.cargo_config_above`](../troubleshooting.md#restorecargo_config_above) | none | operator |
| [`restore.interpreter_unavailable`](../troubleshooting.md#restoreinterpreter_unavailable) | none | operator |
| [`restore.repository_denied`](../troubleshooting.md#restorerepository_denied) | none | operator |
| [`restore.repository_unreachable`](../troubleshooting.md#restorerepository_unreachable) | none | operator |
| [`restore.timeout`](../troubleshooting.md#restoretimeout) | none | operator |
| [`restore.disk_limit`](../troubleshooting.md#restoredisk_limit) | none | bundle |
| [`restore.disk_low`](../troubleshooting.md#restoredisk_low) | none | operator |
| [`restore.private_registry_unsupported`](../troubleshooting.md#restoreprivate_registry_unsupported) | none | operator |
| [`restore.build_note_unknown`](../troubleshooting.md#restorebuild_note_unknown) | none | operator |

## instance

| Code | HTTP | Fault |
| --- | --- | --- |
| [`instance.readiness_timeout`](../troubleshooting.md#instancereadiness_timeout) | none | bundle |
| [`instance.exited_at_start`](../troubleshooting.md#instanceexited_at_start) | none | bundle |
| [`instance.oom_killed`](../troubleshooting.md#instanceoom_killed) | none | bundle |
| [`instance.stopped`](../troubleshooting.md#instancestopped) | none | hub |
| [`instance.lost`](../troubleshooting.md#instancelost) | none | hub |

## run

| Code | HTTP | Fault |
| --- | --- | --- |
| [`run.already_active`](../troubleshooting.md#runalready_active) | 409 | caller |
| [`run.queue_full`](../troubleshooting.md#runqueue_full) | 429 | caller |
| [`run.failed`](../troubleshooting.md#runfailed) | none | bundle |
| [`run.oom_killed`](../troubleshooting.md#runoom_killed) | none | bundle |
| [`run.output_refused`](../troubleshooting.md#runoutput_refused) | none | bundle |
| [`run.output_too_large`](../troubleshooting.md#runoutput_too_large) | none | bundle |
| [`run.timed_out`](../troubleshooting.md#runtimed_out) | none | caller |
| [`run.cancelled`](../troubleshooting.md#runcancelled) | none | caller |
| [`run.lost`](../troubleshooting.md#runlost) | none | hub |

## space

| Code | HTTP | Fault |
| --- | --- | --- |
| [`space.not_deployed`](../troubleshooting.md#spacenot_deployed) | 404 | caller |
| [`space.at_capacity`](../troubleshooting.md#spaceat_capacity) | 503 | operator |
| [`space.crash_loop`](../troubleshooting.md#spacecrash_loop) | 503 | bundle |
| [`space.no_type`](../troubleshooting.md#spaceno_type) | 409 | caller |
| [`space.external_name_taken`](../troubleshooting.md#spaceexternal_name_taken) | 409 | caller |
| [`space.galaxy_owned`](../troubleshooting.md#spacegalaxy_owned) | 409 | caller |

## node

| Code | HTTP | Fault |
| --- | --- | --- |
| [`node.at_capacity`](../troubleshooting.md#nodeat_capacity) | 503 | operator |
| [`node.name_taken`](../troubleshooting.md#nodename_taken) | none | operator |
| [`node.mismatch`](../troubleshooting.md#nodemismatch) | none | operator |
| [`node.filesystem`](../troubleshooting.md#nodefilesystem) | none | operator |
| [`node.session_elsewhere`](../troubleshooting.md#nodesession_elsewhere) | 503 | operator |
| [`node.space_elsewhere`](../troubleshooting.md#nodespace_elsewhere) | 503 | operator |
| [`node.unconfirmed`](../troubleshooting.md#nodeunconfirmed) | none | operator |
| [`node.runtime_dir`](../troubleshooting.md#noderuntime_dir) | none | operator |
| [`node.not_drainable`](../troubleshooting.md#nodenot_drainable) | 409 | operator |
| [`node.draining`](../troubleshooting.md#nodedraining) | 503 | operator |

## isolation

| Code | HTTP | Fault |
| --- | --- | --- |
| [`isolation.protection_missing`](../troubleshooting.md#isolationprotection_missing) | 503 | operator |

## storage

| Code | HTTP | Fault |
| --- | --- | --- |
| [`storage.no_space`](../troubleshooting.md#storageno_space) | 503 | operator |
| [`storage.database_unavailable`](../troubleshooting.md#storagedatabase_unavailable) | 503 | operator |
| [`storage.database_in_use`](../troubleshooting.md#storagedatabase_in_use) | none | operator |
| [`storage.database_moved`](../troubleshooting.md#storagedatabase_moved) | none | operator |
| [`storage.database_unsupported`](../troubleshooting.md#storagedatabase_unsupported) | none | operator |
| [`storage.installation_mismatch`](../troubleshooting.md#storageinstallation_mismatch) | none | operator |

## address

| Code | HTTP | Fault |
| --- | --- | --- |
| [`address.domain_not_allowed`](../troubleshooting.md#addressdomain_not_allowed) | 403 | caller |
| [`address.invalid_domain`](../troubleshooting.md#addressinvalid_domain) | 400 | caller |

## integration

| Code | HTTP | Fault |
| --- | --- | --- |
| [`integration.not_found`](../troubleshooting.md#integrationnot_found) | 404 | caller |
| [`integration.invalid`](../troubleshooting.md#integrationinvalid) | 400 | caller |
| [`integration.discovery_failed`](../troubleshooting.md#integrationdiscovery_failed) | 502 | operator |
| [`integration.kind_mismatch`](../troubleshooting.md#integrationkind_mismatch) | 400 | caller |
| [`integration.attach_refused`](../troubleshooting.md#integrationattach_refused) | 409 | caller |
| [`integration.not_attached`](../troubleshooting.md#integrationnot_attached) | 403 | caller |
| [`integration.identity_invalid`](../troubleshooting.md#integrationidentity_invalid) | 403 | caller |
| [`integration.not_connected`](../troubleshooting.md#integrationnot_connected) | 409 | caller |
| [`integration.reconnect_needed`](../troubleshooting.md#integrationreconnect_needed) | 409 | caller |
| [`integration.consent_needed`](../troubleshooting.md#integrationconsent_needed) | 409 | caller |
| [`integration.owner_approval_needed`](../troubleshooting.md#integrationowner_approval_needed) | 409 | caller |
| [`integration.unavailable`](../troubleshooting.md#integrationunavailable) | 503 | operator |

## source

| Code | HTTP | Fault |
| --- | --- | --- |
| [`source.invalid`](../troubleshooting.md#sourceinvalid) | 400 | caller |
| [`source.not_set`](../troubleshooting.md#sourcenot_set) | 409 | caller |
| [`source.changed`](../troubleshooting.md#sourcechanged) | 409 | caller |
| [`source.connection_missing`](../troubleshooting.md#sourceconnection_missing) | 409 | caller |
| [`source.not_found`](../troubleshooting.md#sourcenot_found) | 422 | caller |
| [`source.too_large`](../troubleshooting.md#sourcetoo_large) | 413 | bundle |
| [`source.rejected`](../troubleshooting.md#sourcerejected) | 422 | bundle |
| [`source.unavailable`](../troubleshooting.md#sourceunavailable) | 502 | operator |
| [`source.follow_disabled`](../troubleshooting.md#sourcefollow_disabled) | 409 | operator |
| [`source.follow_owner_integration`](../troubleshooting.md#sourcefollow_owner_integration) | 409 | caller |

## hub

| Code | HTTP | Fault |
| --- | --- | --- |
| [`hub.self_access_off`](../troubleshooting.md#hubself_access_off) | 403 | caller |

## schedule

| Code | HTTP | Fault |
| --- | --- | --- |
| [`schedule.invalid`](../troubleshooting.md#scheduleinvalid) | 400 | caller |
| [`schedule.too_frequent`](../troubleshooting.md#scheduletoo_frequent) | 400 | caller |
| [`schedule.not_job`](../troubleshooting.md#schedulenot_job) | 409 | caller |
| [`schedule.not_set`](../troubleshooting.md#schedulenot_set) | 404 | caller |

## mail

| Code | HTTP | Fault |
| --- | --- | --- |
| [`mail.invalid`](../troubleshooting.md#mailinvalid) | 400 | caller |
| [`mail.recipient_not_allowed`](../troubleshooting.md#mailrecipient_not_allowed) | 400 | caller |
| [`mail.not_configured`](../troubleshooting.md#mailnot_configured) | 409 | operator |
| [`mail.not_job`](../troubleshooting.md#mailnot_job) | 409 | caller |

## hook

| Code | HTTP | Fault |
| --- | --- | --- |
| [`hook.not_found`](../troubleshooting.md#hooknot_found) | 404 | caller |
| [`hook.inactive`](../troubleshooting.md#hookinactive) | 403 | caller |
| [`hook.rate_limited`](../troubleshooting.md#hookrate_limited) | 429 | caller |
| [`hook.not_job`](../troubleshooting.md#hooknot_job) | 409 | caller |
| [`hook.disabled`](../troubleshooting.md#hookdisabled) | 409 | operator |
| [`hook.too_many`](../troubleshooting.md#hooktoo_many) | 409 | caller |
| [`hook.signature_invalid`](../troubleshooting.md#hooksignature_invalid) | 401 | caller |
| [`hook.not_json`](../troubleshooting.md#hooknot_json) | 415 | caller |
| [`hook.not_creator`](../troubleshooting.md#hooknot_creator) | 403 | caller |

## notify

| Code | HTTP | Fault |
| --- | --- | --- |
| [`notify.disabled`](../troubleshooting.md#notifydisabled) | 409 | operator |
| [`notify.not_set`](../troubleshooting.md#notifynot_set) | 404 | caller |
| [`notify.suspended`](../troubleshooting.md#notifysuspended) | 409 | caller |
| [`notify.address_invalid`](../troubleshooting.md#notifyaddress_invalid) | 400 | caller |
| [`notify.address_refused`](../troubleshooting.md#notifyaddress_refused) | 400 | caller |
| [`notify.host_not_allowed`](../troubleshooting.md#notifyhost_not_allowed) | 400 | caller |

## foreign

| Code | HTTP | Fault |
| --- | --- | --- |
| [`foreign.format_unknown`](../troubleshooting.md#foreignformat_unknown) | 400 | caller |
| [`foreign.not_held`](../troubleshooting.md#foreignnot_held) | 404 | caller |
| [`foreign.convert_timeout`](../troubleshooting.md#foreignconvert_timeout) | none | bundle |

## connect

| Code | HTTP | Fault |
| --- | --- | --- |
| [`connect.manifest_invalid`](../troubleshooting.md#connectmanifest_invalid) | none | bundle |
| [`connect.mode_unsupported`](../troubleshooting.md#connectmode_unsupported) | none | bundle |
| [`connect.requirements_unsupported`](../troubleshooting.md#connectrequirements_unsupported) | none | bundle |
| [`connect.resolve_failed`](../troubleshooting.md#connectresolve_failed) | none | bundle |
| [`connect.lockfile_missing`](../troubleshooting.md#connectlockfile_missing) | none | bundle |
| [`connect.package_source_unsupported`](../troubleshooting.md#connectpackage_source_unsupported) | none | bundle |
| [`connect.disabled`](../troubleshooting.md#connectdisabled) | 409 | operator |

## params

| Code | HTTP | Fault |
| --- | --- | --- |
| [`params.invalid`](../troubleshooting.md#paramsinvalid) | 400 | caller |
| [`params.owner_only`](../troubleshooting.md#paramsowner_only) | 403 | caller |
| [`params.use_variant`](../troubleshooting.md#paramsuse_variant) | 409 | caller |

## variants

| Code | HTTP | Fault |
| --- | --- | --- |
| [`variants.invalid`](../troubleshooting.md#variantsinvalid) | 400 | caller |
| [`variants.unknown`](../troubleshooting.md#variantsunknown) | 404 | caller |

## backend

| Code | HTTP | Fault |
| --- | --- | --- |
| [`backend.unknown`](../troubleshooting.md#backendunknown) | 400 | bundle |
| [`backend.closed`](../troubleshooting.md#backendclosed) | 409 | caller |
| [`backend.not_allowed`](../troubleshooting.md#backendnot_allowed) | 403 | caller |
| [`backend.mismatch`](../troubleshooting.md#backendmismatch) | 409 | caller |
| [`backend.stopped`](../troubleshooting.md#backendstopped) | 503 | operator |
| [`backend.missing`](../troubleshooting.md#backendmissing) | 503 | operator |
| [`backend.weaker`](../troubleshooting.md#backendweaker) | 409 | caller |
| [`backend.is_default`](../troubleshooting.md#backendis_default) | 409 | caller |
| [`backend.image_unknown`](../troubleshooting.md#backendimage_unknown) | 400 | bundle |
| [`backend.image_unusable`](../troubleshooting.md#backendimage_unusable) | 409 | operator |
| [`backend.image_missing`](../troubleshooting.md#backendimage_missing) | 503 | operator |
| [`backend.environment_missing`](../troubleshooting.md#backendenvironment_missing) | 503 | operator |
| [`backend.runtime_unavailable`](../troubleshooting.md#backendruntime_unavailable) | 503 | operator |
| [`backend.runtime_refused`](../troubleshooting.md#backendruntime_refused) | none | operator |
| [`backend.uids_exhausted`](../troubleshooting.md#backenduids_exhausted) | 409 | operator |
| [`backend.no_capacity`](../troubleshooting.md#backendno_capacity) | 503 | operator |
| [`backend.forbidden`](../troubleshooting.md#backendforbidden) | 503 | operator |
| [`backend.pod_mutated`](../troubleshooting.md#backendpod_mutated) | 503 | operator |
| [`backend.image_wrong_platform`](../troubleshooting.md#backendimage_wrong_platform) | 409 | operator |
| [`backend.image_changed`](../troubleshooting.md#backendimage_changed) | 409 | operator |
| [`backend.volume_mismatch`](../troubleshooting.md#backendvolume_mismatch) | 503 | operator |
| [`backend.listener_exposed`](../troubleshooting.md#backendlistener_exposed) | 409 | bundle |
| [`backend.pod_evicted`](../troubleshooting.md#backendpod_evicted) | 503 | operator |
| [`backend.pod_gone`](../troubleshooting.md#backendpod_gone) | 503 | operator |
| [`backend.start_interrupted`](../troubleshooting.md#backendstart_interrupted) | 503 | operator |
| [`backend.authority_rotated`](../troubleshooting.md#backendauthority_rotated) | 503 | operator |
| [`backend.epoch_ahead`](../troubleshooting.md#backendepoch_ahead) | 503 | operator |
| [`backend.agent_unbound`](../troubleshooting.md#backendagent_unbound) | 503 | operator |

## safeguards

| Code | HTTP | Fault |
| --- | --- | --- |
| [`safeguards.backend_unprotected`](../troubleshooting.md#safeguardsbackend_unprotected) | 409 | operator |

## rebuild

| Code | HTTP | Fault |
| --- | --- | --- |
| [`rebuild.in_progress`](../troubleshooting.md#rebuildin_progress) | 409 | caller |
