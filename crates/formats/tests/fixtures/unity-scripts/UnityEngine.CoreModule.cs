// Names only: what the reader needs to know of Unity's own classes.
//
// The three assemblies in this folder are compiled from these three sources
// with the C# compiler of any .NET SDK. No file of Unity is involved:
//   csc -target:library -deterministic -debug- -nowarn:169,414,649 -nostdlib
//       -r:mscorlib.dll UnityEngine.CoreModule.cs
// and the other two with -r:UnityEngine.CoreModule.dll as well.
using System;
using System.Collections.Generic;

namespace UnityEngine
{
    public class Object { int m_InstanceID; }
    public class Component : Object { }
    public class Behaviour : Component { }
    public class MonoBehaviour : Behaviour { }
    public class ScriptableObject : Object { }
    public sealed class GameObject : Object { }
    public sealed class SerializeField : Attribute { }
    public sealed class SerializeReference : Attribute { }
    public struct Vector2 { public float x, y; }
    public struct Color { public float r, g, b, a; }
    public class AnimationCurve { IntPtr m_Ptr; }
    public class Gradient { IntPtr m_Ptr; }
    public class GUIStyle { IntPtr m_Ptr; }
}

namespace UnityEngine.Events
{
    [Serializable]
    public class UnityEvent { [SerializeField] List<PersistentCall> m_Calls; }

    [Serializable]
    class PersistentCall
    {
        [SerializeField] UnityEngine.Object m_Target;
        [SerializeField] string m_MethodName;
        [SerializeField] string m_StringArgument;
        [SerializeField] bool m_BoolArgument;
        [SerializeField] int m_CallState;
    }
}

namespace UnityEngine.UI
{
    public class Button : MonoBehaviour { [SerializeField] UnityEngine.Events.UnityEvent m_OnClick; }
}
