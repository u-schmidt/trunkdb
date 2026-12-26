namespace TrunkDb;

/// <summary>Indexes on a list of names that is an array or a list already
/// (SPEC §215.6): beside the collection's own methods, not overloads of
/// them, which would leave <c>["team", "name"]</c> ambiguous.</summary>
public static class CollectionIndexes
{
    /// <summary>Makes an index on <paramref name="fields"/>, in their order, if there is none; true if it made one.</summary>
    public static bool EnsureIndex<T>(
        this Collection<T> collection, IEnumerable<string> fields, bool unique = false, bool sparse = false) =>
        collection.EnsureIndex(Fields(fields), unique, sparse);

    /// <summary>Drops the index on <paramref name="fields"/>; false if there is none.</summary>
    public static bool DropIndex<T>(this Collection<T> collection, IEnumerable<string> fields) =>
        collection.DropIndex(Fields(fields));

    private static IReadOnlyList<IndexField> Fields(IEnumerable<string> fields)
    {
        ArgumentNullException.ThrowIfNull(fields);
        return fields.Select(field => new IndexField(field)).ToList();
    }
}
