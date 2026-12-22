// Scripts of an imaginary game: one field per rule of Unity's serializer.
using System;
using System.Collections.Generic;
using UnityEngine;
using UnityEngine.Events;

// A type that moved to another assembly.
[assembly: System.Runtime.CompilerServices.TypeForwardedTo(typeof(Vector2))]

public enum Mood : byte { Calm, Angry }

public enum Place { Town, Cave }

[Serializable]
public struct Cost { public short gold; public bool paid; }

[Serializable]
public class Pair<T> { public string key; public T value; }

[Serializable]
public class Step
{
    public string text;
    public List<Step> next;
}

public class NotSaved { public string text; }

[Serializable]
public abstract class Reward { public string text; }

public interface IGoal { }

public class QuestBase<T> : MonoBehaviour
{
    public T first;
    [SerializeField] string title;
}

public class Quest : QuestBase<string>
{
    public const string Version = "1";
    public static string shared;
    public readonly string fixedText;
    [NonSerialized] public string notSaved;
    string hidden;
    public bool done;
    public Mood mood;
    public Place place;
    public long seed;
    public bool[] flags;
    public Mood[] moods;
    public Cost cost;
    public List<Cost> costs;
    public Pair<Pair<int>> pair;
    public Color color;
    public AnimationCurve curve;
    public Gradient gradient;
    public GameObject target;
    public List<Quest> following;
    public NotSaved plain;
    public Reward reward;
    public IGoal goal;
    public Dictionary<string, object> table;
    public int[,] grid;
    public int[][] jagged;
    public Action callback;
    public UnityEvent onDone;
    public string ending;
}

public class Story : MonoBehaviour { public Step start; }

[Serializable]
public class Eight<A, B, C, D, E, F, G, H>
{
    public A a; public B b; public C c; public D d; public E e; public F f; public G g; public H h;
}

[Serializable]
public class Room<T> { public Room<Eight<T, T, T, T, T, T, T, T>> next; }

public class Maze : MonoBehaviour { public Room<int> start; }

[Serializable]
public class Hall<T> { public T door; public Hall<Eight<T, T, T, T, T, T, T, T>> next; }

public class Palace : MonoBehaviour { public Hall<int> north, south, east, west; }

public class Graph : MonoBehaviour { public string title; [SerializeReference] public IGoal goal; }

public class Skin : MonoBehaviour { public string title; public GUIStyle style; }

[Serializable]
public class Perk
{
    public string Name;
    public string Description;
    public string SessionRule;
}

public class PerkBook : MonoBehaviour
{
    public int Count;
    public List<Perk> Perks;
}

public class PerkButton : MonoBehaviour
{
    public string Label;
    public string RequiredPerk;
}

public class Journal : MonoBehaviour
{
    public Page last;

    [Serializable]
    public class Page { public string text; }
}
