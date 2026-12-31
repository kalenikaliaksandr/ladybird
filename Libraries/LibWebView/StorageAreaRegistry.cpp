/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/QuickSort.h>
#include <LibWebView/PageKeeper.h>
#include <LibWebView/StorageAreaRegistry.h>

namespace WebView {

StorageAreaRegistry& StorageAreaRegistry::the()
{
    // Outlives the process, rather than running a destructor at exit.
    static auto* registry = new StorageAreaRegistry;
    return *registry;
}

void StorageAreaRegistry::remove_areas_of(Badge<StorageJar>, StorageJar& jar)
{
    auto areas = m_areas.take(&jar);
    if (!areas.has_value())
        return;
    for (auto const& entry : *areas) {
        for (auto const& listener_id : entry.value.listener_ids)
            m_live_connections.remove(listener_id.value);
    }
}

StorageAreaRegistry::Area* StorageAreaRegistry::area_for(StorageJar& jar, StorageBottleLocation const& location)
{
    auto areas = m_areas.get(&jar);
    if (!areas.has_value())
        return nullptr;
    auto area = areas->get(location);
    if (!area.has_value())
        return nullptr;
    return &*area;
}

Vector<ParkedStorageArea> StorageAreaRegistry::areas_of(StorageAreaListener const& listener) const
{
    Vector<ParkedStorageArea> areas;
    for (auto const& [id, connection] : m_live_connections) {
        if (connection.listener == &listener)
            areas.append({ id, connection.location, connection.session_storage_owner });
    }
    quick_sort(areas, [](auto const& a, auto const& b) { return a.id < b.id; });
    return areas;
}

ErrorOr<StorageAreaRegistry::Connection> StorageAreaRegistry::connect_again(StorageAreaListener& listener, StorageJar& jar, ParkedStorageArea const& area)
{
    if (area.location.storage_key.is_empty() || (area.session_storage_owner.has_value() && (!area.session_storage_owner->namespace_id || !area.session_storage_owner->local_id)))
        return Error::from_string_literal("InvalidStorageAreaLocation");
    if (area.session_storage_owner.has_value() != (area.location.storage_endpoint == StorageEndpointType::SessionStorage))
        return Error::from_string_literal("InvalidStorageAreaOwner");
    auto connection = connect(listener, jar, area.location.storage_endpoint, area.location.storage_key, area.id, area.session_storage_owner);
    if (!connection.has_value())
        return Error::from_string_literal("CannotReconnectStorageArea");
    return connection.release_value();
}

Optional<StorageAreaRegistry::Connection> StorageAreaRegistry::connect(StorageAreaListener& listener, StorageJar& jar, StorageEndpointType storage_endpoint, String const& storage_key, Optional<Web::StorageAPI::StorageAreaId> saved_id, Optional<Web::HTML::CrossProcessId> session_storage_owner)
{
    if (saved_id.has_value()) {
        if (!saved_id->value() || saved_id->value() == NumericLimits<u64>::max() || m_live_connections.contains(*saved_id) || was_issued_to(listener, *saved_id))
            return {};
        if (auto* area = area_for(jar, { storage_endpoint, storage_key }); area && area->listener_ids.contains(&listener))
            return {};
    } else if (m_next_id == NumericLimits<u64>::max()) {
        return {};
    }
    if (storage_endpoint != StorageEndpointType::LocalStorage && storage_endpoint != StorageEndpointType::SessionStorage)
        return {};

    // NB: A bottle that cannot be read is unavailable, as one that the jar cannot resolve is, rather than empty.
    jar.mark_accessed(storage_endpoint, storage_key);
    auto items = jar.get_all_items(storage_endpoint, storage_key);
    auto usage = jar.bottle_usage(storage_endpoint, storage_key);
    if (items.is_error() || usage.is_error())
        return {};

    StorageBottleLocation location { storage_endpoint, storage_key };
    auto& area = m_areas.ensure(&jar).ensure(location, [&] { return Area { &jar, storage_endpoint, storage_key, {} }; });

    // A listener that connects again to an area it already mirrors has let its old mirror go; anything still
    // addressed to that one is dropped from here on.
    if (auto previous = area.listener_ids.get(&listener); previous.has_value())
        m_live_connections.remove(*previous);

    auto id = saved_id.value_or(Web::StorageAPI::StorageAreaId { m_next_id });
    m_next_id = max(m_next_id, id.value() + 1);
    area.listener_ids.set(&listener, id);
    m_live_connections.set(id, LiveConnection { &jar, location, session_storage_owner, &listener });
    m_issued_ids.ensure(&listener).set(id);

    return Connection { id, items.release_value(), usage.value() };
}

void StorageAreaRegistry::disconnect(StorageAreaListener& listener, Web::StorageAPI::StorageAreaId id)
{
    auto live = m_live_connections.get(id);
    if (!live.has_value() || live->listener != &listener)
        return;
    auto connection = *live;
    m_live_connections.remove(id);

    auto* area = area_for(*connection.jar, connection.location);
    if (!area)
        return;
    if (auto current = area->listener_ids.get(&listener); current.has_value() && *current == id)
        area->listener_ids.remove(&listener);
    if (!area->listener_ids.is_empty())
        return;

    // An area lives as long as something mirrors it.
    auto areas = m_areas.get(connection.jar);
    areas->remove(connection.location);
    if (areas->is_empty())
        m_areas.remove(connection.jar);
}

void StorageAreaRegistry::remove_listener(StorageAreaListener& listener)
{
    auto ids = m_issued_ids.take(&listener);
    if (!ids.has_value())
        return;
    for (auto id : *ids)
        disconnect(listener, id);
}

bool StorageAreaRegistry::was_issued_to(StorageAreaListener const& listener, Web::StorageAPI::StorageAreaId id) const
{
    auto ids = m_issued_ids.get(&listener);
    return ids.has_value() && ids->contains(id);
}

StorageAreaRegistry::Area* StorageAreaRegistry::connected_area(StorageAreaListener& listener, Web::StorageAPI::StorageAreaId id)
{
    auto live = m_live_connections.get(id);
    if (!live.has_value() || live->listener != &listener)
        return nullptr;
    return area_for(*live->jar, live->location);
}

// NB: When the bottle cannot be read either, the writer takes back the one write rather than be told the bottle is
//     empty.
void StorageAreaRegistry::refuse_write(StorageAreaListener& listener, Web::StorageAPI::StorageAreaId id, Area const& area)
{
    auto items = area.jar->get_all_items(area.storage_endpoint, area.storage_key);
    if (items.is_error())
        listener.storage_area_write_failed(id);
    else
        listener.storage_area_write_refused(id, items.release_value());
}

void StorageAreaRegistry::set_item(StorageAreaListener& listener, Web::StorageAPI::StorageAreaId id, Utf16String const& key, Utf16String const& value, String const& url)
{
    auto* area = connected_area(listener, id);
    if (!area)
        return;

    m_current_write = CurrentWrite { &listener, url };
    auto result = area->jar->set_item(area->storage_endpoint, area->storage_key, key, value);
    m_current_write.clear();

    // The writer applied the write to its mirror before sending it, on the strength of the same quota rule — so a
    // refusal means another process filled the bottle in between, and the writer has to reload it to agree again.
    if (result.has<StorageOperationError>())
        refuse_write(listener, id, *area);
    else
        listener.storage_area_write_acknowledged(id);
}

void StorageAreaRegistry::remove_item(StorageAreaListener& listener, Web::StorageAPI::StorageAreaId id, Utf16String const& key, String const& url)
{
    auto* area = connected_area(listener, id);
    if (!area)
        return;

    m_current_write = CurrentWrite { &listener, url };
    auto succeeded = area->jar->remove_item(area->storage_endpoint, area->storage_key, key);
    m_current_write.clear();

    // NB: A write that the database could not take is undone in the writer's mirror, as a refused set is.
    if (!succeeded)
        refuse_write(listener, id, *area);
    else
        listener.storage_area_write_acknowledged(id);
}

void StorageAreaRegistry::clear(StorageAreaListener& listener, Web::StorageAPI::StorageAreaId id, String const& url)
{
    auto* area = connected_area(listener, id);
    if (!area)
        return;

    m_current_write = CurrentWrite { &listener, url };
    auto succeeded = area->jar->clear_storage_key(area->storage_endpoint, area->storage_key);
    m_current_write.clear();

    // NB: A write that the database could not take is undone in the writer's mirror, as a refused set is.
    if (!succeeded)
        refuse_write(listener, id, *area);
    else
        listener.storage_area_write_acknowledged(id);
}

void StorageAreaRegistry::did_change(Badge<StorageJar>, StorageJar& jar, StorageChange const& change)
{
    Optional<String> writer_url;
    StorageAreaListener* writer = nullptr;
    if (m_current_write.has_value()) {
        writer = m_current_write->writer;
        writer_url = m_current_write->url;
    }

    if (auto* area = area_for(jar, { change.storage_endpoint, change.storage_key })) {
        // The writer already applied its own change; everyone else learns of it here, each under its own id.
        for (auto const& listener_id : area->listener_ids) {
            auto* listener = listener_id.key;
            if (listener == writer)
                continue;
            if (change.type == StorageChange::Type::Reset) {
                // NB: A mirror whose bottle cannot be read keeps what it shows rather than be told the bottle is empty.
                if (auto items = jar.get_all_items(change.storage_endpoint, change.storage_key); !items.is_error())
                    listener->storage_area_reset(listener_id.value, items.release_value());
            } else {
                listener->storage_area_changed(listener_id.value, change.key, change.old_value, change.new_value, writer_url.value_or(change.storage_key));
            }
        }
    }

    PageKeeper::storage_was_changed(jar, { change, writer_url.value_or(change.storage_key) }, writer);

    if (on_change_for_devtools)
        on_change_for_devtools(jar, change);
}

void StorageAreaRegistry::tell_of_earlier_change(StorageAreaListener& listener, StorageJar& jar, StorageChange const& change, String const& url)
{
    auto* area = area_for(jar, { change.storage_endpoint, change.storage_key });
    if (!area)
        return;
    if (auto id = area->listener_ids.get(&listener); id.has_value())
        listener.storage_area_changed(*id, change.key, change.old_value, change.new_value, url);
}

void StorageAreaRegistry::tell_of_all_items(StorageAreaListener& listener, Web::StorageAPI::StorageAreaId id)
{
    auto* area = connected_area(listener, id);
    if (!area)
        return;
    if (auto items = area->jar->get_all_items(area->storage_endpoint, area->storage_key); !items.is_error())
        listener.storage_area_reset(id, items.release_value());
}

}
