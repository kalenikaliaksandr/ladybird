/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/AnyOf.h>
#include <AK/Hex.h>
#include <AK/LexicalPath.h>
#include <AK/NeverDestroyed.h>
#include <AK/Random.h>
#include <LibCore/BrowserVersion.h>
#include <LibCore/Directory.h>
#include <LibCore/Environment.h>
#include <LibCore/File.h>
#include <LibCore/System.h>
#include <LibFileSystem/FileSystem.h>
#include <LibHTTP/Cache/Utilities.h>
#include <LibWebView/BuildInformation.h>
#include <LibWebView/SavedPages.h>
#include <LibWebView/StringFFI.h>

namespace WebView {

Vector<HTTP::Header> SavedPage::headers_to_keep(HTTP::HeaderList const& headers)
{
    // NB: A header that is not here is kept, such as the policies.
    static constexpr Array headers_that_are_done {
        "clear-site-data"sv,
        "connection"sv,
        "content-disposition"sv,
        "content-encoding"sv,
        "content-length"sv,
        "keep-alive"sv,
        "link"sv,
        "location"sv,
        "refresh"sv,
        "set-cookie"sv,
        "strict-transport-security"sv,
        "transfer-encoding"sv,
        "www-authenticate"sv,
    };
    Vector<HTTP::Header> kept;
    for (auto const& header : headers) {
        if (!any_of(headers_that_are_done, [&](auto name) { return header.name.equals_ignoring_ascii_case(name); }))
            kept.append(header);
    }
    return kept;
}

Web::SavedPageBuild const& SavedPageStore::build()
{
    static NeverDestroyed<Web::SavedPageBuild> build { [] {
        auto commit = Core::Environment::get("LADYBIRD_COMMIT_FOR_TESTING"sv).value_or(LADYBIRD_COMMIT);
        return Web::SavedPageBuild {
            .release = MUST(String::from_utf8(BROWSER_VERSION ""sv)),
            .commit = MUST(String::from_utf8(commit)),
        };
    }() };
    return *build;
}

ErrorOr<NonnullOwnPtr<SavedPageStore>> SavedPageStore::create_temporary(ByteString directory)
{
    TRY(Core::Directory::create(directory, Core::Directory::CreateDirectories::Yes, 0700));
    return adopt_own(*new SavedPageStore(move(directory)));
}

SavedPageStore::SavedPageStore(ByteString directory)
    : m_directory(move(directory))
{
}

SavedPageStore::~SavedPageStore()
{
    if (auto result = FileSystem::remove(m_directory, FileSystem::RecursionMode::Allowed); result.is_error())
        warnln("Unable to remove the saved pages in {}: {}", m_directory, result.error());
}

ByteString SavedPageStore::path_of(SavedPage const& page) const
{
    return LexicalPath::join(m_directory, ByteString::formatted("{}.page", page.name)).string();
}

ErrorOr<SavedPageStore::NewPage> SavedPageStore::create_page()
{
    auto page = adopt_ref(*new SavedPage);
    page->name = encode_hex(get_random<Array<u8, 16>>().span());
    page->key = get_random<Web::SavedPageKey>();
    auto file = TRY(Core::File::open(path_of(*page), Core::File::OpenMode::ReadWrite | Core::File::OpenMode::MustBeNew, 0600));
    return NewPage { move(page), IPC::File::adopt_file(move(file)) };
}

ErrorOr<IPC::File> SavedPageStore::open_page(SavedPage const& page) const
{
    return IPC::File::adopt_file(TRY(Core::File::open(path_of(page), Core::File::OpenMode::Read)));
}

void SavedPageStore::remove_page(SavedPage const& page)
{
    if (auto result = FileSystem::remove(path_of(page), FileSystem::RecursionMode::Disallowed); result.is_error() && result.error().code() != ENOENT)
        warnln("Unable to remove a saved page: {}", result.error());
}

}
